//! # Parser Module
//!
//! The parser transforms a stream of tokens into an Abstract Syntax Tree (AST).
//! It implements Restrict Language's unique OSV (Object-Subject-Verb) syntax
//! and handles affine type constraints during parsing.
//!
//! ## Key Features
//!
//! - **OSV Syntax**: Natural handling of the pipe operator (`|>`)
//! - **Pattern Matching**: Comprehensive pattern support including list patterns
//! - **Generic Functions**: Type parameters with bounds and derivation constraints
//! - **Prototype System**: Parsing of `clone` and `freeze` operations
//!
//! ## Example
//!
//! ```rust
//! use restrict_lang::parser::parse_program;
//!
//! let input = r#"fun main: () -> String = { "Hello, World!" }"#;
//!
//! let (remaining, ast) = parse_program(input).unwrap();
//! assert!(remaining.trim().is_empty());
//! assert_eq!(ast.declarations.len(), 1);
//! ```

use crate::ast::*;
use crate::lexer::Token;
use nom::{
    branch::alt,
    combinator::{cut, map, opt, value},
    error::ErrorKind,
    multi::{many0, many1, separated_list0, separated_list1},
    sequence::{delimited, preceded, tuple},
    IResult,
};

/// The error type of every parser function.
///
/// It has the shape of `nom::error::Error` (`input` is the remaining source
/// where parsing stopped, `code` the failed combinator) and adds the message
/// of a Restrict-specific syntax error. `input` of such a failure is the
/// remaining source at the point the parser actually failed, so a diagnostic
/// reads the position from it instead of searching the source for the message.
///
/// A failure whose `message` is set but whose `located` flag is `false` was
/// raised by a site that does not hold its own position yet; the diagnostic
/// layer still searches the source for those (see
/// [`user_syntax_failure_unlocated`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ParseFailure<'a> {
    pub input: &'a str,
    pub code: ErrorKind,
    pub message: Option<&'static str>,
    pub located: bool,
}

impl<'a> ParseFailure<'a> {
    pub fn new(input: &'a str, code: ErrorKind) -> Self {
        ParseFailure {
            input,
            code,
            message: None,
            located: false,
        }
    }
}

impl<'a> nom::error::ParseError<&'a str> for ParseFailure<'a> {
    fn from_error_kind(input: &'a str, kind: ErrorKind) -> Self {
        ParseFailure::new(input, kind)
    }

    fn append(_input: &'a str, _kind: ErrorKind, other: Self) -> Self {
        other
    }
}

impl<'a> From<nom::error::Error<&'a str>> for ParseFailure<'a> {
    fn from(error: nom::error::Error<&'a str>) -> Self {
        ParseFailure::new(error.input, error.code)
    }
}

/// Type alias for parser results.
type ParseResult<'a, T> = IResult<&'a str, T, ParseFailure<'a>>;

/// The remaining source starting at the first token of `input`.
fn token_start(input: &str) -> &str {
    skip(input).map_or(input, |(rest, ())| rest)
}

/// The source range from the first token of `start` up to `end`, the
/// remaining input right after the last token.
fn span_between(start: &str, end: &str) -> Span {
    Span {
        start_rest: token_start(start).len(),
        end_rest: end.len(),
    }
}

/// Record the range `start..end` on `expr` unless the parser already recorded
/// a narrower one (a parenthesized expression keeps the range of its content).
fn spanned(expr: Expr, start: &str, end: &str) -> Expr {
    expr.with_span_if_missing(span_between(start, end))
}

/// Record on `expr` a range that begins where `first` begins and ends at
/// `end`. For expressions built around an already parsed leftmost operand.
fn grown_from(expr: Expr, first: Option<Span>, end: &str) -> Expr {
    match first {
        Some(first_span) => expr.with_span_if_missing(Span {
            start_rest: first_span.start_rest,
            end_rest: end.len(),
        }),
        None => expr,
    }
}

/// A range that begins at the first token of `start`, for [`grown_from`]. Use
/// this instead of the leftmost operand's own range when that operand may be
/// parenthesized, since a parenthesized expression keeps the range of its
/// content and the enclosing expression must still begin at the `(`.
fn begins_at(start: &str) -> Option<Span> {
    Some(span_between(start, start))
}

/// Run an expression parser and record its source range on the result.
fn with_source_span<'a>(
    input: &'a str,
    parser: fn(&'a str) -> ParseResult<'a, Expr>,
) -> ParseResult<'a, Expr> {
    let (rest, expr) = parser(input)?;
    Ok((rest, spanned(expr, input, rest)))
}

fn lift_error(error: nom::Err<nom::error::Error<&str>>) -> nom::Err<ParseFailure<'_>> {
    error.map(ParseFailure::from)
}

/// The lexer's `lex_token`, with its error converted to [`ParseFailure`].
///
/// A malformed label (`return@` with no name, `then@{`) and an `@` that is not
/// part of a label are syntax errors here, located at the `@`'s token. Every
/// grammar rule reads tokens through this function, so no rule can accept them.
fn lex_token(input: &str) -> ParseResult<'_, Token> {
    match crate::lexer::lex_token(input) {
        Ok((_, Token::BadLabel(kind))) => user_syntax_failure(input, kind.message()),
        Ok(lexed) => Ok(lexed),
        Err(error) => {
            let at = skip(input).map_or(input, |(rest, ())| rest);
            if let Some(after_at) = at.strip_prefix('@') {
                // A space on exactly one side is the misspelling of a label
                // (`return @map`, `name @{`); a lone `@` is just stray.
                let space_before = at.len() != input.len();
                let next = after_at.chars().next();
                let space_after = next.is_some_and(char::is_whitespace);
                let attached_after =
                    next.is_some_and(|ch| ch == '{' || ch == '_' || ch.is_alphabetic());
                let space_around =
                    (space_before && attached_after) || (!space_before && space_after);
                return user_syntax_failure(at, crate::lexer::stray_at_message(space_around));
            }
            Err(lift_error(error))
        }
    }
}

/// The lexer's `skip`, with its error converted to [`ParseFailure`].
fn skip(input: &str) -> ParseResult<'_, ()> {
    crate::lexer::skip(input).map_err(lift_error)
}

const GENERIC_FORM_ERROR: &str = "generic forms are not supported yet; declare a non-generic form";
const GENERIC_TAKES_ERROR: &str =
    "generic or temporal takes targets are not supported yet; adopt a form for a concrete nominal type";
const ASSOCIATED_FORM_TYPE_ERROR: &str =
    "source-level associated form types are not supported yet; forms may only require typed methods";
const DEFAULT_FORM_METHOD_ERROR: &str =
    "default form method bodies are not supported yet; implement the method in a takes declaration";
const CONDITIONAL_TAKES_ERROR: &str = "conditional takes declarations are not supported yet";
const EXPORTED_TAKES_ERROR: &str =
    "takes declarations cannot be public; export the form and nominal type instead";
const UNSUPPORTED_IMPORT_ALIAS_ERROR: &str =
    "string import paths and import aliases are unsupported in v0.0.1; use dotted source imports such as import module.{item}";
const UNSUPPORTED_RE_EXPORT_ERROR: &str =
    "re-exports are unsupported in v0.0.1; import declarations must stay at the source module boundary";
const STALE_LET_ERROR: &str =
    "stale syntax `let` is not valid Restrict; use `val` for immutable bindings";
const STALE_IF_ERROR: &str =
    "stale syntax `if (...)` is not valid Restrict; use condition-first `then` expressions";
const STALE_VAL_MUT_ERROR: &str =
    "stale syntax `val mut` is not valid Restrict; write mutable bindings as `mut val`";
const TRADITIONAL_CALL_ERROR: &str =
    "traditional calls like `add(1, 2)` are not valid Restrict; use OSV syntax such as `(1, 2) add` or `value |> add`";
const STALE_OPTION_VALUE_ERROR: &str =
    "unqualified Option value construction is not valid Restrict; write `value Option::Some` or `() Option::None` (pipe is optional for `Option::Some`)";
const STALE_RESULT_VALUE_ERROR: &str =
    "traditional Result value construction is not valid Restrict; write `value Result::Ok` or `error Result::Err` (pipe is optional)";
const BUILTIN_CONSTRUCTOR_TYPE_ARGUMENT_ERROR: &str =
    "write qualified OSV such as `() Option::None`; built-in constructors for Option or Result do not take source type arguments, so provide the full type through an annotation or typed context";
const STALE_UNIT_ERROR: &str =
    "stale syntax `Unit` is not valid Restrict; use `()` for the unit value or unit type";
const STALE_FUNCTION_DECL_ERROR: &str =
    "stale function declaration syntax is not valid Restrict; write `fun name: (param: Type, ...) = { ... }` and use `()` for no parameters";
const ANONYMOUS_SCOPE_ARITY_ERROR: &str =
    "anonymous exact-once scopes require exactly one value binder; use `{ it ... }` or `{ |value| ... }`";
const MULTI_VALUE_SCOPE_COUNT_ERROR: &str =
    "a scope opened from several values needs one binder per value, as in `(a, b) { |left, right| ... }`; the number of binders must match the number of values";
const MULTI_VALUE_SCOPE_IMPLICIT_ERROR: &str =
    "a scope opened from several values must name one binder per value, as in `(a, b) { |left, right| ... }`; `it` is only available when a scope is opened from one value";
const MULTI_VALUE_SCOPE_EMPTY_ERROR: &str =
    "a scope opened from several values must name one binder per value, as in `(a, b) { |left, right| ... }`; `{ || ... }` has no binders";

const ARGUMENT_TUPLE_INDEX_ERROR: &str =
    "an argument tuple such as `(a, b)` is not a value and cannot be indexed; pipe it to a verb such as `(a, b) |> make_list` and index the result, or write a space before `[` to start a separate list literal";

const INDEX_SYNTAX_ERROR: &str =
    "a `[` that directly follows a value starts an index and needs an expression and a closing `]`, as in `xs[0]`; write a space before `[` to start a separate list literal";

const FALLBACK_MISSING_RHS_ERROR: &str =
    "`??` needs a fallback value on its right, such as `value ?? 0`; write a pipe in the fallback with parentheses as `value ?? (key |> load)`, or leave the scope with `return`, `break`, or `continue`";

/// Expects a specific token and consumes it.
///
/// Returns an error if the next token doesn't match.
fn expect_token<'a>(expected: Token) -> impl Fn(&'a str) -> ParseResult<'a, ()> {
    move |input| {
        let original_input = input;
        let (input, token) = lex_token(input)?;
        if token == expected {
            Ok((input, ()))
        } else {
            // Return error with the original input to allow backtracking
            Err(nom::Err::Error(ParseFailure::new(
                original_input,
                ErrorKind::Tag,
            )))
        }
    }
}

/// Whether the next token opens a scope written in block form: a `{`, or a
/// block label directly before one (`name@{`).
fn opens_scope(input: &str) -> bool {
    matches!(
        lex_token(input),
        Ok((_, Token::LBrace | Token::BlockLabel(_)))
    )
}

fn has_newline_before_next_token(input: &str) -> bool {
    let Ok((rest, _)) = skip(input) else {
        return false;
    };
    let consumed = &input[..input.len() - rest.len()];
    consumed.contains('\n') || consumed.contains('\r')
}

/// A syntax error with a Restrict-specific message, located at `at`.
///
/// `at` is the remaining source from the token the error is about; leading
/// whitespace and comments are skipped here so callers can pass the input they
/// were handed.
fn user_syntax_failure<'a, T>(at: &'a str, message: &'static str) -> ParseResult<'a, T> {
    let at = skip(at).map_or(at, |(rest, ())| rest);
    Err(nom::Err::Failure(ParseFailure {
        input: at,
        code: ErrorKind::Fail,
        message: Some(message),
        located: true,
    }))
}

/// A syntax error with a message but no recorded position.
///
/// Only the declaration-level errors that have not been moved to
/// [`user_syntax_failure`] use this. The diagnostic layer searches the source
/// for their message.
fn user_syntax_failure_unlocated<'a, T>(message: &'static str) -> ParseResult<'a, T> {
    Err(nom::Err::Failure(ParseFailure {
        input: "",
        code: ErrorKind::Fail,
        message: Some(message),
        located: false,
    }))
}

fn starts_with_word(input: &str, word: &str) -> bool {
    let trimmed = input.trim_start();
    let Some(rest) = trimmed.strip_prefix(word) else {
        return false;
    };
    rest.chars()
        .next()
        .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_')
}

fn starts_with_let_binding(input: &str) -> bool {
    starts_with_word(input, "let")
}

fn starts_with_if_parens(input: &str) -> bool {
    let trimmed = input.trim_start();
    let Some(rest) = trimmed.strip_prefix("if") else {
        return false;
    };
    rest.trim_start().starts_with('(')
}

fn starts_with_val_mut(input: &str) -> bool {
    let trimmed = input.trim_start();
    let Some(rest) = trimmed.strip_prefix("val") else {
        return false;
    };
    starts_with_word(rest, "mut")
}

/// Parses an identifier.
///
/// # Example
///
/// ```
/// // Parses: myVariable, userName, _private
/// ```
fn ident(input: &str) -> ParseResult<'_, String> {
    let original_input = input;
    let (input, token) = lex_token(input)?;
    match token {
        Token::Ident(name) => Ok((input, name)),
        _ => Err(nom::Err::Error(ParseFailure::new(
            original_input,
            ErrorKind::Tag,
        ))),
    }
}

/// Parses a type expression.
///
/// Handles both simple types, generic types, and temporal types.
///
/// # Examples
///
/// ```
/// // Simple types: Int32, String, Point
/// // Generic types: List<Int32>, Result<String, Error>
/// // Temporal types: File<~f>, Transaction<~tx, ~db>
/// ```
fn parse_type(input: &str) -> ParseResult<'_, Type> {
    parse_function_type(input)
}

enum TypeArg {
    Type(Type),
    Temporal(String),
}

fn parse_type_arg(input: &str) -> ParseResult<'_, TypeArg> {
    alt((
        map(
            preceded(expect_token(Token::Tilde), ident),
            TypeArg::Temporal,
        ),
        |input| {
            let original_input = input;
            let (input, token) = lex_token(input)?;
            match token {
                Token::IntLit(value) if value >= 0 => {
                    Ok((input, TypeArg::Type(Type::Named(value.to_string()))))
                }
                _ => Err(nom::Err::Error(ParseFailure::new(
                    original_input,
                    ErrorKind::Tag,
                ))),
            }
        },
        map(parse_type, TypeArg::Type),
    ))(input)
}

fn parse_function_type(input: &str) -> ParseResult<'_, Type> {
    let parenthesized = delimited(
        expect_token(Token::LParen),
        separated_list0(expect_token(Token::Comma), parse_type),
        expect_token(Token::RParen),
    )(input);
    // A confirmed failure inside the parentheses (for example a stale `Unit`)
    // must reach the user instead of being retried as a plain type atom.
    if let Err(err @ nom::Err::Failure(_)) = parenthesized {
        return Err(err);
    }
    if let Ok((after_params, params)) = parenthesized {
        if let Ok((after_arrow, _)) = expect_token::<'_>(Token::ThinArrow)(after_params) {
            let (input, return_type) = parse_type(after_arrow)?;
            return Ok((input, Type::Function(params, Box::new(return_type))));
        }

        if let [single] = params.as_slice() {
            return Ok((after_params, single.clone()));
        }

        if params.is_empty() {
            return Ok((after_params, Type::Named("Unit".to_string())));
        }
    }

    let (input, param_type) = parse_type_atom(input)?;
    if let Ok((input, _)) = expect_token::<'_>(Token::ThinArrow)(input) {
        let (input, return_type) = parse_type(input)?;
        Ok((
            input,
            Type::Function(vec![param_type], Box::new(return_type)),
        ))
    } else {
        Ok((input, param_type))
    }
}

fn parse_type_atom(input: &str) -> ParseResult<'_, Type> {
    if let Ok((_, Token::Unit)) = lex_token(input) {
        return user_syntax_failure(input, STALE_UNIT_ERROR);
    }

    let (input, name) = ident(input)?;
    let (input, type_params) = opt(delimited(
        expect_token(Token::Lt),
        separated_list0(expect_token(Token::Comma), parse_type_arg),
        expect_token(Token::Gt),
    ))(input)?;

    match type_params {
        Some(params) => {
            // Check if all are temporal
            let all_temporal = params
                .iter()
                .all(|param| matches!(param, TypeArg::Temporal(_)));
            let all_regular = params.iter().all(|param| matches!(param, TypeArg::Type(_)));

            if all_temporal {
                // All temporal: File<~f>
                Ok((
                    input,
                    Type::Temporal(
                        name,
                        params
                            .into_iter()
                            .map(|param| match param {
                                TypeArg::Temporal(name) => name,
                                TypeArg::Type(_) => unreachable!(),
                            })
                            .collect(),
                    ),
                ))
            } else if all_regular {
                // All regular types: Vec<String>
                let types = params
                    .into_iter()
                    .map(|param| match param {
                        TypeArg::Type(ty) => ty,
                        TypeArg::Temporal(_) => unreachable!(),
                    })
                    .collect();
                Ok((input, Type::Generic(name, types)))
            } else {
                // Mixed not supported yet
                Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag)))
            }
        }
        None => Ok((input, Type::Named(name))),
    }
}

fn field_decl(input: &str) -> ParseResult<'_, FieldDecl> {
    let (input, name) = ident(input)?;
    let (input, _) = expect_token(Token::Colon)(input)?;
    let (input, ty) = parse_type(input)?;
    Ok((input, FieldDecl { name, ty }))
}

fn field_decls(input: &str) -> ParseResult<'_, Vec<FieldDecl>> {
    let mut fields = Vec::new();
    let mut remaining = input;

    loop {
        let (input, _) = skip(remaining)?;

        if expect_token::<'_>(Token::RBrace)(input).is_ok() {
            return Ok((input, fields));
        }

        let (input, field) = field_decl(input)?;
        fields.push(field);

        let (input, _) = opt(expect_token(Token::Comma))(input)?;
        remaining = input;
    }
}

fn record_decl(input: &str) -> ParseResult<'_, RecordDecl> {
    let (input, _) = expect_token(Token::Record)(input)?;
    let (input, name) = ident(input)?;

    // Parse optional type parameters: <T, ~f>
    let (input, type_params) = opt(|input| {
        let (input, _) = expect_token(Token::Lt)(input)?;
        let (input, params) = separated_list1(expect_token(Token::Comma), type_param)(input)?;
        let (input, _) = expect_token(Token::Gt)(input)?;
        Ok((input, params))
    })(input)?;
    let type_params = type_params.unwrap_or_default();

    // Parse optional temporal constraints: where ~tx within ~db
    let (input, temporal_constraints) = opt(|input| {
        let (input, _) = expect_token(Token::Where)(input)?;
        separated_list1(expect_token(Token::Comma), temporal_constraint)(input)
    })(input)?;
    let temporal_constraints = temporal_constraints.unwrap_or_default();

    let (input, _) = expect_token(Token::LBrace)(input)?;
    let (input, fields) = field_decls(input)?;
    let (input, _) = expect_token(Token::RBrace)(input)?;

    // For now, skip freeze/sealed checks to debug parsing issue
    let frozen = false;
    let sealed = false;

    Ok((
        input,
        RecordDecl {
            name,
            type_params,
            temporal_constraints,
            fields,
            frozen,
            sealed,
            parent_hash: None,
        },
    ))
}

fn enum_variant_decl(input: &str) -> ParseResult<'_, EnumVariantDecl> {
    let (input, name) = ident(input)?;
    let (input, payload) = opt(delimited(
        expect_token(Token::LParen),
        parse_type,
        expect_token(Token::RParen),
    ))(input)?;
    Ok((input, EnumVariantDecl { name, payload }))
}

fn enum_decl(input: &str) -> ParseResult<'_, EnumDecl> {
    let (input, _) = expect_token(Token::Enum)(input)?;
    let (input, name) = ident(input)?;
    let (input, _) = expect_token(Token::LBrace)(input)?;

    let (mut input, first) = enum_variant_decl(input)?;
    let mut variants = vec![first];

    loop {
        let (after_comma, _) = opt(expect_token(Token::Comma))(input)?;
        input = after_comma;

        if let Ok((after_brace, _)) = expect_token::<'_>(Token::RBrace)(input) {
            return Ok((after_brace, EnumDecl { name, variants }));
        }

        // Whitespace and newlines are already skipped by token parsing, so a
        // comma is optional between variants while a trailing comma is also
        // accepted.
        let (after_variant, variant) = enum_variant_decl(input)?;
        variants.push(variant);
        input = after_variant;
    }
}

// Parse a temporal constraint: ~tx within ~db
fn temporal_constraint(input: &str) -> ParseResult<'_, TemporalConstraint> {
    let (input, _) = expect_token(Token::Tilde)(input)?;
    let (input, inner) = ident(input)?;
    let (input, _) = expect_token(Token::Within)(input)?;
    let (input, _) = expect_token(Token::Tilde)(input)?;
    let (input, outer) = ident(input)?;
    Ok((input, TemporalConstraint { inner, outer }))
}

fn param(input: &str) -> ParseResult<'_, Param> {
    // For now, skip context bounds since we don't have @ token
    let context_bound = None;

    let (input, name) = ident(input)?;
    let (input, _) = expect_token(Token::Colon)(input)?;
    let (input, ty) = parse_type(input)?;
    Ok((
        input,
        Param {
            name,
            ty,
            context_bound,
        },
    ))
}

fn block_expr(input: &str) -> ParseResult<'_, BlockExpr> {
    let (input, _) = expect_token(Token::LBrace)(input)?;
    block_expr_body(input)
}

/// Parse a block after its opening brace has already been consumed.
///
/// Scoped verb clauses reuse the ordinary block grammar after an optional
/// lambda-style binder header, so keeping the body parser separate prevents
/// the two block forms from drifting apart.
fn block_expr_body(input: &str) -> ParseResult<'_, BlockExpr> {
    // Parse statements and expressions carefully
    let mut statements = Vec::new();
    let mut remaining = input;
    let mut final_expr = None;

    loop {
        // Skip whitespace and comments before each statement/expression
        let (rest, _) = skip(remaining)?;
        remaining = rest;

        // Check if we've reached the closing brace
        if let Ok((after_brace, _)) = expect_token::<'_>(Token::RBrace)(remaining) {
            remaining = after_brace;
            break;
        }

        if starts_with_let_binding(remaining) {
            return user_syntax_failure(remaining, STALE_LET_ERROR);
        }
        if starts_with_if_parens(remaining) {
            return user_syntax_failure(remaining, STALE_IF_ERROR);
        }
        if starts_with_val_mut(remaining) {
            return user_syntax_failure(remaining, STALE_VAL_MUT_ERROR);
        }

        // Declarations begin with reserved keywords, so they form an
        // unambiguous boundary even though ordinary whitespace does not.
        match bind_decl(remaining) {
            Ok((after_bind, bind_decl)) => {
                statements.push(Stmt::Binding(bind_decl));
                // A semicolon is optional after a declaration. It is required only
                // when the following source could otherwise extend the expression.
                let (after_semi, _) = opt(expect_token(Token::Semicolon))(after_bind)?;
                remaining = after_semi;
                continue;
            }
            // A committed failure inside the initializer (for example a `??`
            // with no fallback) must reach the user instead of being retried
            // as an expression statement, which would only blame the `val`.
            Err(err @ nom::Err::Failure(_)) => return Err(err),
            Err(_) => {}
        }

        // Try to parse an assignment
        match assignment_stmt(remaining) {
            Ok((after_assign, assign_stmt)) => {
                statements.push(assign_stmt);
                // A semicolon explicitly terminates an otherwise extendable value.
                let (after_semi, _) = opt(expect_token(Token::Semicolon))(after_assign)?;
                remaining = after_semi;
                continue;
            }
            // Past `name =` the statement is an assignment, so a confirmed
            // failure in its right side belongs to the user.
            Err(err @ nom::Err::Failure(_)) => return Err(err),
            Err(_) => {}
        }

        // Ordinary whitespace, including newlines, never terminates an
        // expression. Parse the maximal expression and let `;` establish an
        // explicit boundary when another expression follows.
        let (after_expr, expr) = expression(remaining)?;

        // Peek ahead to see if this is the final expression
        if let Ok((_, _)) = expect_token::<'_>(Token::RBrace)(after_expr) {
            // This is the final expression
            final_expr = Some(Box::new(expr));
            remaining = after_expr;
        } else {
            // This is a statement expression
            statements.push(Stmt::Expr(Box::new(expr)));
            // If another expression follows, `;` is its explicit boundary.
            let (after_semi, _) = opt(expect_token(Token::Semicolon))(after_expr)?;
            remaining = after_semi;
        }
    }

    Ok((
        remaining,
        BlockExpr {
            statements,
            expr: final_expr,
        },
    ))
}

fn fun_decl(input: &str) -> ParseResult<'_, FunDecl> {
    // Skip leading whitespace
    let (input, _) = skip(input)?;

    // Check for optional async keyword
    let (input, is_async) = opt(expect_token(Token::Async))(input)?;
    let is_async = is_async.is_some();

    let (input, _) = expect_token(Token::Fun)(input)?;
    let result = cut(|input| fun_decl_after_keyword(input, is_async))(input);
    result
}

/// Parse a function after the `fun` keyword has committed the declaration.
///
/// Without this cut point, an error deep inside a function body backtracks to
/// the beginning of the declaration and the CLI highlights `fun` instead of
/// the expression that actually failed.
fn fun_decl_after_keyword(input: &str, is_async: bool) -> ParseResult<'_, FunDecl> {
    let (input, name) = ident(input)?;

    if matches!(lex_token(input), Ok((_, Token::Assign))) {
        return user_syntax_failure_unlocated(STALE_FUNCTION_DECL_ERROR);
    }
    let (input, _) = expect_token(Token::Colon)(input)?;

    let (input, type_params) = opt(|input| {
        let (input, _) = expect_token(Token::Lt)(input)?;
        let (input, params) = separated_list1(expect_token(Token::Comma), type_param)(input)?;
        let (input, _) = expect_token(Token::Gt)(input)?;
        Ok((input, params))
    })(input)?;
    let type_params = type_params.unwrap_or_default();

    if !matches!(lex_token(input), Ok((_, Token::LParen))) {
        return user_syntax_failure_unlocated(STALE_FUNCTION_DECL_ERROR);
    }
    let (input, _) = expect_token(Token::LParen)(input)?;
    let (input, params) = separated_list0(expect_token(Token::Comma), param)(input)?;
    let (input, _) = expect_token(Token::RParen)(input)?;

    let (input, return_type) = opt(|input| {
        let (input, _) = expect_token(Token::ThinArrow)(input)?;
        parse_type(input)
    })(input)?;

    let (input, temporal_constraints) = opt(|input| {
        let (input, _) = expect_token(Token::Where)(input)?;
        separated_list1(expect_token(Token::Comma), temporal_constraint)(input)
    })(input)?;
    let temporal_constraints = temporal_constraints.unwrap_or_default();

    let (input, _) = expect_token(Token::Assign)(input)?;

    let (input, body) = block_expr(input)?;

    Ok((
        input,
        FunDecl {
            name,
            is_async,
            type_params,
            temporal_constraints,
            params,
            return_type,
            body,
        },
    ))
}

// Parse a type parameter with optional bounds: T: Display + Clone and derivation bound: T from ParentType
// Also supports temporal type parameters: ~t
fn type_param(input: &str) -> ParseResult<'_, TypeParam> {
    // Check if this is a temporal type parameter
    let (input, is_temporal) = opt(expect_token(Token::Tilde))(input)?;
    let is_temporal = is_temporal.is_some();

    let (input, name) = ident(input)?;

    // Temporal parameters don't have trait bounds or derivation bounds
    if is_temporal {
        return Ok((
            input,
            TypeParam {
                name,
                bounds: vec![],
                derivation_bound: None,
                of_forms: vec![],
                is_temporal: true,
            },
        ));
    }

    // Parse optional derivation bound: from ParentType
    let (input, derivation_bound) = opt(|input| {
        let (input, _) = expect_token(Token::From)(input)?;
        let (input, parent_name) = ident(input)?;
        Ok((input, parent_name))
    })(input)?;

    // Parse optional trait bounds: : Display + Clone + Debug
    let (input, bounds) = opt(|input| {
        let (input, _) = expect_token(Token::Colon)(input)?;
        separated_list1(
            expect_token(Token::Plus), // + for trait bounds
            |input| {
                let (input, trait_name) = ident(input)?;
                Ok((input, TypeBound { trait_name }))
            },
        )(input)
    })(input)?;

    let bounds = bounds.unwrap_or_default();

    // Parse form constraints: T of Showable + Comparable
    let (input, of_forms) = opt(|input| {
        let (input, _) = expect_token(Token::Of)(input)?;
        separated_list1(expect_token(Token::Plus), ident)(input)
    })(input)?;
    let of_forms = of_forms.unwrap_or_default();

    Ok((
        input,
        TypeParam {
            name,
            bounds,
            derivation_bound,
            of_forms,
            is_temporal: false,
        },
    ))
}

#[allow(dead_code)]
fn impl_block(input: &str) -> ParseResult<'_, ImplBlock> {
    let (input, _) = expect_token(Token::Impl)(input)?;
    let (input, target) = ident(input)?;
    let (input, _) = expect_token(Token::LBrace)(input)?;
    let (input, functions) = many0(fun_decl)(input)?;
    let (input, _) = expect_token(Token::RBrace)(input)?;
    Ok((input, ImplBlock { target, functions }))
}

fn context_decl(input: &str) -> ParseResult<'_, ContextDecl> {
    let (input, _) = expect_token(Token::Context)(input)?;
    let (input, name) = ident(input)?;

    // Parse optional type parameters (including temporal): <~fs>
    let (input, _type_params) = opt(|input| {
        let (input, _) = expect_token(Token::Lt)(input)?;
        let (input, params) = separated_list1(expect_token(Token::Comma), type_param)(input)?;
        let (input, _) = expect_token(Token::Gt)(input)?;
        Ok((input, params))
    })(input)?;

    // TODO: Handle type parameters in context declaration
    // For now, we'll ignore them until we update the ContextDecl struct

    let (input, _) = expect_token(Token::LBrace)(input)?;
    let (input, fields) = field_decls(input)?;
    let (input, _) = expect_token(Token::RBrace)(input)?;
    Ok((input, ContextDecl { name, fields }))
}

pub fn bind_decl(input: &str) -> ParseResult<'_, BindDecl> {
    let (input, mutable) = opt(expect_token(Token::Mut))(input)?;
    let (input, _) = expect_token(Token::Val)(input)?;

    let (input, bind_pattern) = pattern(input)?;

    let (input, type_annotation) = opt(preceded(expect_token(Token::Colon), parse_type))(input)?;
    let (input, _) = expect_token(Token::Assign)(input)?;
    let (input, value) = expression(input)?;
    Ok((
        input,
        BindDecl {
            mutable: mutable.is_some(),
            pattern: bind_pattern,
            type_annotation,
            value: Box::new(value),
        },
    ))
}

fn literal(input: &str) -> ParseResult<'_, Expr> {
    let start = input;
    let (input, token) = lex_token(input)?;
    match token {
        Token::IntLit(n) => Ok((input, Expr::new(ExprKind::IntLit(n)))),
        Token::FloatLit(f) => Ok((input, Expr::new(ExprKind::FloatLit(f)))),
        Token::StringLit(s) => Ok((input, Expr::new(ExprKind::StringLit(s)))),
        Token::CharLit(c) => Ok((input, Expr::new(ExprKind::CharLit(c)))),
        Token::True => Ok((input, Expr::new(ExprKind::BoolLit(true)))),
        Token::False => Ok((input, Expr::new(ExprKind::BoolLit(false)))),
        Token::Unit => user_syntax_failure(start, STALE_UNIT_ERROR),
        _ => Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag))),
    }
}

fn field_init(input: &str) -> ParseResult<'_, FieldInit> {
    alt((
        // Parse spread expression: ...expr
        |input| {
            let (input, _) = expect_token(Token::DotDotDot)(input)?;
            let (input, expr) = expression(input)?;
            Ok((input, FieldInit::Spread(Box::new(expr))))
        },
        // Parse regular field assignment: name: value
        |input| {
            let (input, name) = ident(input)?;
            let (input, _) = expect_token(Token::Colon)(input)?;
            let (input, value) = expression(input)?;
            Ok((
                input,
                FieldInit::Field {
                    name,
                    value: Box::new(value),
                },
            ))
        },
    ))(input)
}

fn record_lit(input: &str) -> ParseResult<'_, RecordLit> {
    alt((
        // Try to parse named record literal first: TypeName { ... }
        |input| {
            let (input, name) = ident(input)?;
            let (input, _) = expect_token(Token::LBrace)(input)?;
            let parse_fields = |input| {
                let (input, fields) =
                    separated_list0(expect_token(Token::Comma), field_init)(input)?;
                let (input, _) = expect_token(Token::RBrace)(input)?;
                Ok((input, fields))
            };
            // Upper-camel identifiers are nominal type constructors in the
            // documented source style. Once their opening brace is present,
            // keep an invalid field at that location instead of backtracking
            // into `Identifier` followed by an unrelated block expression.
            // Lowercase verbs must retain backtracking for scoped clauses such
            // as `values map { it + 1 }`.
            let (input, fields) = if name.chars().next().is_some_and(char::is_uppercase) {
                cut(parse_fields)(input)?
            } else {
                parse_fields(input)?
            };
            Ok((input, RecordLit { name, fields }))
        },
        // Parse anonymous record literal: { ... }
        |input| {
            let (input, _) = expect_token(Token::LBrace)(input)?;
            let (input, fields) = separated_list0(expect_token(Token::Comma), field_init)(input)?;
            let (input, _) = expect_token(Token::RBrace)(input)?;
            Ok((
                input,
                RecordLit {
                    name: String::new(),
                    fields,
                },
            ))
        },
    ))(input)
}

#[allow(dead_code)]
fn unary_expr(input: &str) -> ParseResult<'_, Expr> {
    with_source_span(input, unary_expr_unspanned)
}

fn unary_expr_unspanned(input: &str) -> ParseResult<'_, Expr> {
    alt((
        |input| {
            let (input, _) = expect_token(Token::Minus)(input)?;
            let (input, expr) = unary_expr(input)?;
            Ok((
                input,
                Expr::new(ExprKind::Unary(UnaryExpr {
                    op: UnaryOp::Neg,
                    expr: Box::new(expr),
                })),
            ))
        },
        |input| {
            let (input, _) = expect_token(Token::Not)(input)?;
            let (input, expr) = unary_expr(input)?;
            Ok((
                input,
                Expr::new(ExprKind::Unary(UnaryExpr {
                    op: UnaryOp::Not,
                    expr: Box::new(expr),
                })),
            ))
        },
        postfix_expr,
    ))(input)
}

fn atom_expr(input: &str) -> ParseResult<'_, Expr> {
    with_source_span(input, atom_expr_unspanned)
}

fn atom_expr_unspanned(input: &str) -> ParseResult<'_, Expr> {
    alt((
        literal,
        unit_expr,
        map(expect_token(Token::Break), |_| Expr::new(ExprKind::Break)),
        map(expect_token(Token::Continue), |_| {
            Expr::new(ExprKind::Continue)
        }),
        lambda_expr, // Try lambda before other expressions that use |
        stale_option_value_expr,
        list_lit, // Try list literal before record
        map(record_lit, |r| Expr::new(ExprKind::RecordLit(r))), // Try record_lit before ident
        variant_ref_expr, // Try qualified variants before identifiers
        map(ident, |i| Expr::new(ExprKind::Ident(i))),
        delimited(
            expect_token(Token::LParen),
            expression,
            expect_token(Token::RParen),
        ),
        with_expr,
        map(block_expr, |b| Expr::new(ExprKind::Block(b))),
    ))(input)
}

fn variant_path(input: &str) -> ParseResult<'_, VariantPath> {
    let start = input;
    let (input, enum_name) = ident(input)?;
    let (input, _) = expect_token(Token::ColonColon)(input)?;
    let (input, variant_name) = alt((
        ident,
        value("Some".to_string(), expect_token(Token::Some)),
        value("None".to_string(), expect_token(Token::None)),
    ))(input)?;
    let path = VariantPath {
        enum_name,
        variant_name,
    };
    if path.builtin().is_some() && expect_token::<'_>(Token::Lt)(input).is_ok() {
        return user_syntax_failure(start, BUILTIN_CONSTRUCTOR_TYPE_ARGUMENT_ERROR);
    }
    Ok((input, path))
}

fn variant_ref_expr(input: &str) -> ParseResult<'_, Expr> {
    map(variant_path, |path| Expr::new(ExprKind::VariantRef(path)))(input)
}

fn unit_expr(input: &str) -> ParseResult<'_, Expr> {
    let (input, _) = expect_token(Token::LParen)(input)?;
    let (input, _) = expect_token(Token::RParen)(input)?;
    Ok((input, Expr::new(ExprKind::Unit)))
}

fn stale_option_value_expr(input: &str) -> ParseResult<'_, Expr> {
    match lex_token(input) {
        Ok((_, Token::Some | Token::None)) => user_syntax_failure(input, STALE_OPTION_VALUE_ERROR),
        _ => Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag))),
    }
}

fn list_lit(input: &str) -> ParseResult<'_, Expr> {
    let (input, _) = expect_token(Token::LBracket)(input)?;

    if let Ok((input, _)) = expect_token::<'_>(Token::RBracket)(input) {
        return Ok((input, Expr::new(ExprKind::ListLit(Vec::new()))));
    }

    let (input, first) = expression(input)?;
    if let Ok((input, _)) = expect_token::<'_>(Token::DotDot)(input) {
        let (input, end) = expression(input)?;
        let (input, _) = expect_token(Token::RBracket)(input)?;
        return Ok((
            input,
            Expr::new(ExprKind::RangeLit(RangeLit {
                start: Box::new(first),
                end: Box::new(end),
            })),
        ));
    }

    let (input, rest) = many0(preceded(
        expect_token(Token::Comma),
        map(expression, Box::new),
    ))(input)?;
    let (input, _) = expect_token(Token::RBracket)(input)?;
    let mut elements = vec![Box::new(first)];
    elements.extend(rest);
    Ok((input, Expr::new(ExprKind::ListLit(elements))))
}

fn lambda_expr(input: &str) -> ParseResult<'_, Expr> {
    if let Ok((input, _)) = expect_token::<'_>(Token::Or)(input) {
        let (input, body) = expression(input)?;
        return Ok((
            input,
            Expr::new(ExprKind::Lambda(LambdaExpr {
                params: Vec::new(),
                body: Box::new(body),
                implicit_focus: false,
                block_form: false,
                label: None,
                verb_label: None,
            })),
        ));
    }

    let (input, _) = expect_token(Token::Bar)(input)?;
    let (input, params) = separated_list0(expect_token(Token::Comma), lambda_param)(input)?;
    let (input, _) = expect_token(Token::Bar)(input)?;
    let (input, body) = expression(input)?;
    Ok((
        input,
        Expr::new(ExprKind::Lambda(LambdaExpr {
            params,
            body: Box::new(body),
            implicit_focus: false,
            block_form: false,
            label: None,
            verb_label: None,
        })),
    ))
}

fn lambda_param(input: &str) -> ParseResult<'_, LambdaParam> {
    let (input, name) = ident(input)?;
    let (input, type_annotation) = opt(preceded(expect_token(Token::Colon), parse_type))(input)?;

    Ok((
        input,
        LambdaParam {
            name,
            type_annotation,
        },
    ))
}

/// Parse the scope attached to a scoped OSV verb clause.
///
/// An implicit scope introduces the contextual unary focus binding `it`:
///
/// ```restrict
/// values map { it + 1 }
/// ```
///
/// An explicit scope reuses Restrict's existing lambda binders as its header:
///
/// ```restrict
/// values map { |value| value + 1 }
/// (values, 0) fold { |total, value| total + value }
/// ```
///
/// Both forms elaborate to an ordinary lambda whose body is an ordinary block.
fn scoped_lambda_block(input: &str) -> ParseResult<'_, Expr> {
    with_source_span(input, scoped_lambda_block_unspanned)
}

fn scoped_lambda_block_unspanned(input: &str) -> ParseResult<'_, Expr> {
    let scope_start = input;
    let (input, label) = match lex_token(input)? {
        (after_label, Token::BlockLabel(label)) => (after_label, Some(label)),
        _ => (input, None),
    };
    let (input, _) = expect_token(Token::LBrace)(input)?;

    let (input, params, implicit_focus) =
        if let Ok((input, _)) = expect_token::<'_>(Token::Or)(input) {
            (input, Vec::new(), false)
        } else if let Ok((input, _)) = expect_token::<'_>(Token::Bar)(input) {
            let (input, params) = separated_list1(expect_token(Token::Comma), lambda_param)(input)?;
            let (input, _) = expect_token(Token::Bar)(input)?;
            (input, params, false)
        } else {
            (
                input,
                vec![LambdaParam {
                    name: "it".to_string(),
                    type_annotation: None,
                }],
                true,
            )
        };

    let (after_body, body) = block_expr_body(input)?;
    let scope = span_between(scope_start, after_body);
    let mut body = Expr::new(ExprKind::Block(body));
    body.span = Some(scope);
    Ok((
        after_body,
        Expr::new(ExprKind::Lambda(LambdaExpr {
            params,
            body: Box::new(body),
            implicit_focus,
            block_form: true,
            label,
            verb_label: None,
        })),
    ))
}

fn with_expr(input: &str) -> ParseResult<'_, Expr> {
    let (input, _) = expect_token(Token::With)(input)?;

    // Check if this is a lifetime expression
    if let Ok((_remaining, _)) = expect_token(Token::Lifetime)(input) {
        return with_lifetime_expr(input);
    }

    // Parse context name
    let (input, context_name) = ident(input)?;

    // Prefer `with Context { bindings } { body }` when a second block follows.
    // A confirmed failure (`nom::Err::Failure`) in the bindings or in the body
    // is a user-facing syntax error and must not be retried as another form.
    match context_bindings_block(input) {
        Ok((after_bindings, bindings)) => match block_expr(after_bindings) {
            Ok((after_body, body)) => {
                return Ok((
                    after_body,
                    Expr::new(ExprKind::With(WithExpr {
                        context_name,
                        bindings,
                        body,
                    })),
                ));
            }
            Err(err @ nom::Err::Failure(_)) => return Err(err),
            Err(_) => {}
        },
        Err(err @ nom::Err::Failure(_)) => return Err(err),
        Err(_) => {}
    }

    // Fall back to the existing `with Context { body }` form. If another block
    // follows, the first block was intended as a binding block and must parse as
    // colon-delimited bindings rather than a regular body block.
    let (input, body) = block_expr(input)?;
    if let Ok((_, Token::LBrace)) = lex_token(input) {
        return Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag)));
    }

    Ok((
        input,
        Expr::new(ExprKind::With(WithExpr {
            context_name,
            bindings: Vec::new(),
            body,
        })),
    ))
}

fn context_bindings_block(input: &str) -> ParseResult<'_, Vec<FieldInit>> {
    let (input, _) = expect_token(Token::LBrace)(input)?;
    let (input, bindings) = separated_list0(expect_token(Token::Comma), field_init)(input)?;
    let (input, _) = expect_token(Token::RBrace)(input)?;
    Ok((input, bindings))
}

/// Parses a with lifetime expression.
///
/// # Examples
///
/// ```text
/// with lifetime<~f> { ... }
/// with lifetime { ... }  // anonymous lifetime
/// ```
fn with_lifetime_expr(input: &str) -> ParseResult<'_, Expr> {
    let (input, _) = expect_token(Token::Lifetime)(input)?;

    // Parse optional lifetime parameter
    let (input, lifetime_opt) = opt(delimited(
        expect_token(Token::Lt),
        preceded(expect_token(Token::Tilde), ident),
        expect_token(Token::Gt),
    ))(input)?;

    let (lifetime, anonymous) = match lifetime_opt {
        Some(name) => (name, false),
        None => {
            // For now, use a simple placeholder. In practice, this would be
            // handled by the type checker's lifetime inference
            ("_anon".to_string(), true)
        }
    };

    // Parse optional where clause with temporal constraints
    let (input, constraints) = opt(preceded(
        expect_token(Token::Where),
        separated_list1(expect_token(Token::Comma), temporal_constraint),
    ))(input)?;

    let constraints = constraints.unwrap_or_default();

    let (input, body) = block_expr(input)?;

    Ok((
        input,
        Expr::new(ExprKind::WithLifetime(WithLifetimeExpr {
            lifetime,
            anonymous,
            constraints,
            body,
        })),
    ))
}

fn pattern(input: &str) -> ParseResult<'_, Pattern> {
    alt((
        // Check for wildcard pattern
        |input| {
            let (input, token) = lex_token(input)?;
            match token {
                Token::Ident(s) if s == "_" => Ok((input, Pattern::Wildcard)),
                _ => Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag))),
            }
        },
        some_pattern,
        none_pattern,
        ok_pattern,
        err_pattern,
        enum_variant_pattern,
        record_pattern, // Try record patterns before identifiers
        list_pattern,   // Try list patterns before literals
        unit_pattern,
        map(literal, |expr| match expr.kind {
            ExprKind::IntLit(n) => Pattern::Literal(Literal::Int(n)),
            ExprKind::FloatLit(f) => Pattern::Literal(Literal::Float(f)),
            ExprKind::StringLit(s) => Pattern::Literal(Literal::String(s)),
            ExprKind::CharLit(c) => Pattern::Literal(Literal::Char(c)),
            ExprKind::BoolLit(b) => Pattern::Literal(Literal::Bool(b)),
            ExprKind::Unit => Pattern::Literal(Literal::Unit),
            _ => unreachable!(),
        }),
        map(ident, Pattern::Ident),
    ))(input)
}

fn enum_variant_pattern(input: &str) -> ParseResult<'_, Pattern> {
    let (input, path) = variant_path(input)?;
    let (input, payload) = opt(delimited(
        expect_token(Token::LParen),
        map(pattern, Box::new),
        expect_token(Token::RParen),
    ))(input)?;
    Ok((
        input,
        Pattern::EnumVariant {
            enum_name: path.enum_name,
            variant_name: path.variant_name,
            payload,
        },
    ))
}

fn unit_pattern(input: &str) -> ParseResult<'_, Pattern> {
    let (input, _) = expect_token(Token::LParen)(input)?;
    let (input, _) = expect_token(Token::RParen)(input)?;
    Ok((input, Pattern::Literal(Literal::Unit)))
}

fn some_pattern(input: &str) -> ParseResult<'_, Pattern> {
    let (input, _) = expect_token(Token::Some)(input)?;
    let (input, _) = expect_token(Token::LParen)(input)?;
    let (input, pattern) = pattern(input)?;
    let (input, _) = expect_token(Token::RParen)(input)?;
    Ok((input, Pattern::Some(Box::new(pattern))))
}

fn none_pattern(input: &str) -> ParseResult<'_, Pattern> {
    let (input, _) = expect_token(Token::None)(input)?;
    Ok((input, Pattern::None))
}

fn result_constructor_pattern<'a>(
    input: &'a str,
    expected: &'static str,
) -> ParseResult<'a, Pattern> {
    let (input, name) = ident(input)?;
    if name != expected {
        return Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag)));
    }

    let (input, _) = expect_token(Token::LParen)(input)?;
    let (input, pattern) = pattern(input)?;
    let (input, _) = expect_token(Token::RParen)(input)?;

    match expected {
        "Ok" => Ok((input, Pattern::Ok(Box::new(pattern)))),
        "Err" => Ok((input, Pattern::Err(Box::new(pattern)))),
        _ => unreachable!(),
    }
}

fn ok_pattern(input: &str) -> ParseResult<'_, Pattern> {
    result_constructor_pattern(input, "Ok")
}

fn err_pattern(input: &str) -> ParseResult<'_, Pattern> {
    result_constructor_pattern(input, "Err")
}

fn record_pattern(input: &str) -> ParseResult<'_, Pattern> {
    // Try to parse an identifier followed by {
    let (input, name) = ident(input)?;
    let (input, _) = expect_token(Token::LBrace)(input)?;

    // Parse fields and check for spread
    let mut fields = Vec::new();
    let mut rest = None;
    let mut input = input;

    loop {
        // Check for closing brace
        if let Ok((new_input, _)) = expect_token::<'_>(Token::RBrace)(input) {
            input = new_input;
            break;
        }

        // Check for spread pattern ...rest
        if let Ok((new_input, _)) = expect_token::<'_>(Token::DotDotDot)(input) {
            let (new_input, rest_name) = ident(new_input)?;
            rest = Some(rest_name);
            input = new_input;

            // After spread, only closing brace is allowed
            let (new_input, _) = expect_token(Token::RBrace)(input)?;
            input = new_input;
            break;
        }

        // Parse regular field
        let (new_input, field_name) = ident(input)?;

        // Check if there's a colon for an explicit pattern
        let (new_input, field_pattern) =
            if let Ok((new_input, _)) = expect_token::<'_>(Token::Colon)(new_input) {
                let (new_input, pat) = pattern(new_input)?;
                (new_input, pat)
            } else {
                // Shorthand: just field name binds to a variable
                (new_input, Pattern::Ident(field_name.clone()))
            };

        fields.push((field_name, field_pattern));
        input = new_input;

        // Check for comma
        if let Ok((new_input, _)) = expect_token::<'_>(Token::Comma)(input) {
            input = new_input;
        } else {
            // No comma, expect closing brace
            let (new_input, _) = expect_token(Token::RBrace)(input)?;
            input = new_input;
            break;
        }
    }

    // Return appropriate pattern type based on whether we have spread
    if rest.is_some() || fields.iter().any(|(_, p)| !matches!(p, Pattern::Ident(_))) {
        Ok((
            input,
            Pattern::RecordDestruct {
                type_name: name,
                fields,
                rest,
            },
        ))
    } else {
        // Use simpler Record pattern if no spread and all fields are simple bindings
        Ok((input, Pattern::Record(name, fields)))
    }
}

fn list_pattern(input: &str) -> ParseResult<'_, Pattern> {
    let (input, _) = expect_token(Token::LBracket)(input)?;

    // Check for empty list pattern
    if let Ok((input, _)) = expect_token::<'_>(Token::RBracket)(input) {
        return Ok((input, Pattern::EmptyList));
    }

    // Parse first element
    let (input, first) = pattern(input)?;

    // Check if it's a cons pattern [head | tail]
    if let Ok((input, _)) = expect_token::<'_>(Token::Bar)(input) {
        let (input, tail) = pattern(input)?;
        let (input, _) = expect_token(Token::RBracket)(input)?;
        return Ok((input, Pattern::ListCons(Box::new(first), Box::new(tail))));
    }

    // Otherwise it's an exact pattern [a, b, c]
    let mut patterns = vec![Box::new(first)];

    // Parse remaining elements
    let (input, mut rest) =
        many0(preceded(expect_token(Token::Comma), map(pattern, Box::new)))(input)?;
    patterns.append(&mut rest);

    let (input, _) = expect_token(Token::RBracket)(input)?;
    Ok((input, Pattern::ListExact(patterns)))
}

fn match_arm(input: &str) -> ParseResult<'_, MatchArm> {
    let (input, pattern) = pattern(input)?;
    let (input, _) = expect_token(Token::Arrow)(input)?;
    let (input, body) = block_expr(input)?;
    Ok((input, MatchArm { pattern, body }))
}

fn match_expr(input: &str) -> ParseResult<'_, Expr> {
    let start = input;
    let (input, expr) = pipe_expr(input)?;
    let (input, arms) = opt(preceded(
        expect_token(Token::Match),
        delimited(
            expect_token(Token::LBrace),
            many1(match_arm),
            expect_token(Token::RBrace),
        ),
    ))(input)?;

    match arms {
        Some(arms) => {
            let first = begins_at(start);
            let matched = Expr::new(ExprKind::Match(MatchExpr {
                expr: Box::new(expr),
                arms,
                origin: MatchOrigin::Source,
            }));
            Ok((input, grown_from(matched, first, input)))
        }
        None => Ok((input, expr)),
    }
}

fn while_expr(input: &str) -> ParseResult<'_, Expr> {
    let start = input;
    let (input, expr) = match_expr(input)?;
    let (input, body) = opt(preceded(expect_token(Token::While), block_expr))(input)?;

    match body {
        Some(body) => {
            let first = begins_at(start);
            let looped = Expr::new(ExprKind::While(WhileExpr {
                condition: Box::new(expr),
                body,
            }));
            Ok((input, grown_from(looped, first, input)))
        }
        None => Ok((input, expr)),
    }
}

fn then_expr(input: &str) -> ParseResult<'_, Expr> {
    let start = input;
    let (input, first_cond) = while_expr(input)?;
    let (input, then_part) = opt(preceded(
        expect_token(Token::Then),
        tuple((
            block_expr,
            many0(tuple((
                expect_token(Token::Else),
                while_expr,
                expect_token(Token::Then),
                block_expr,
            ))),
            opt(preceded(expect_token(Token::Else), block_expr)),
        )),
    ))(input)?;

    match then_part {
        Some((then_block, else_ifs, else_block)) => {
            let else_ifs = else_ifs
                .into_iter()
                .map(|(_, cond, _, block)| (Box::new(cond), block))
                .collect();
            let first = begins_at(start);
            let conditional = Expr::new(ExprKind::Then(ThenExpr {
                condition: Box::new(first_cond),
                then_block,
                else_ifs,
                else_block,
            }));
            Ok((input, grown_from(conditional, first, input)))
        }
        None => Ok((input, first_cond)),
    }
}

fn binary_op(input: &str) -> ParseResult<'_, BinaryOp> {
    let (input, token) = lex_token(input)?;
    match token {
        Token::Plus => Ok((input, BinaryOp::Add)),
        Token::Minus => Ok((input, BinaryOp::Sub)),
        Token::Star => Ok((input, BinaryOp::Mul)),
        Token::Slash => Ok((input, BinaryOp::Div)),
        Token::Percent => Ok((input, BinaryOp::Mod)),
        Token::Eq => Ok((input, BinaryOp::Eq)),
        Token::Ne => Ok((input, BinaryOp::Ne)),
        Token::Lt => Ok((input, BinaryOp::Lt)),
        Token::Le => Ok((input, BinaryOp::Le)),
        Token::Gt => Ok((input, BinaryOp::Gt)),
        Token::Ge => Ok((input, BinaryOp::Ge)),
        Token::And => Ok((input, BinaryOp::And)),
        Token::Or => Ok((input, BinaryOp::Or)),
        _ => Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag))),
    }
}

fn binary_precedence(op: &BinaryOp) -> u8 {
    match op {
        BinaryOp::Or => 1,
        BinaryOp::And => 2,
        BinaryOp::Eq | BinaryOp::Ne => 3,
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => 4,
        BinaryOp::Add | BinaryOp::Sub => 5,
        BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => 6,
    }
}

fn pipe_op(input: &str) -> ParseResult<'_, PipeOp> {
    let newline_before = has_newline_before_next_token(input);
    let (after, token) = lex_token(input)?;
    match token {
        Token::Pipe => Ok((after, PipeOp::Pipe)),
        Token::Bar if !newline_before => Ok((after, PipeOp::Bar)),
        _ => Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag))),
    }
}

fn starts_infix_or_pipe(tok: &Token) -> bool {
    matches!(
        tok,
        Token::Plus
            | Token::Minus
            | Token::Star
            | Token::Slash
            | Token::Percent
            | Token::Eq
            | Token::Ne
            | Token::Lt
            | Token::Le
            | Token::Gt
            | Token::Ge
            | Token::And
            | Token::Or
            | Token::Pipe
            | Token::Fallback
            | Token::Bar
    )
}

fn binary_expr(input: &str) -> ParseResult<'_, Expr> {
    binary_expr_min_precedence(input, 1)
}

fn binary_expr_min_precedence(input: &str, min_precedence: u8) -> ParseResult<'_, Expr> {
    let start = input;
    let (mut input, mut left) = call_expr(input)?;

    while let Ok((after_op, op)) = binary_op(input) {
        if matches!(op, BinaryOp::Sub)
            && has_newline_before_next_token(input)
            && !after_op.starts_with(char::is_whitespace)
        {
            break;
        }
        let precedence = binary_precedence(&op);
        if precedence < min_precedence {
            break;
        }

        let (after_right, right) = binary_expr_min_precedence(after_op, precedence + 1)?;
        let first = begins_at(start);
        let combined = Expr::new(ExprKind::Binary(BinaryExpr {
            left: Box::new(left),
            op,
            right: Box::new(right),
        }));
        left = grown_from(combined, first, after_right);
        input = after_right;
    }

    Ok((input, left))
}

fn pipe_expr(input: &str) -> ParseResult<'_, Expr> {
    let start = input;
    let (mut input, mut expr) = binary_expr(input)?;

    loop {
        if let Ok((after_op, ())) = fallback_op(input) {
            let (after_stage, stage) =
                fallback_stage(start, fallback_op_start(input), after_op, expr)?;
            expr = stage;
            input = after_stage;
            continue;
        }

        let Ok((after_op, op)) = pipe_op(input) else {
            break;
        };
        match pipe_stage(input, after_op, op, &expr) {
            Ok((after_stage, stage)) => {
                expr = stage;
                input = after_stage;
            }
            // Leave an unparseable stage unconsumed so the enclosing parser
            // reports the error at the pipe, exactly as before.
            Err(nom::Err::Error(_)) => break,
            Err(err) => return Err(err),
        }
    }

    Ok((input, expr))
}

fn fallback_op(input: &str) -> ParseResult<'_, ()> {
    expect_token(Token::Fallback)(input)
}

/// The remaining source starting at the `??` that `fallback_op` consumed.
fn fallback_op_start(input: &str) -> &str {
    skip(input).map_or(input, |(rest, ())| rest)
}

/// Apply the stage that follows `??` to `value`.
///
/// `value ?? fallback` is sugar for an `Option` match, so the type checker and
/// code generator need no evaluation rule of their own:
///
/// ```restrict
/// value match { Some(payload) => { payload } None => { fallback } }
/// ```
///
/// The fallback sits in the `None` arm, which cannot see the `Some` binder, so
/// the binder name can never capture a name written in the fallback.
fn fallback_stage<'a>(
    start: &'a str,
    op: &'a str,
    input: &'a str,
    value: Expr,
) -> ParseResult<'a, Expr> {
    let (input, fallback) = fallback_rhs(op, input)?;
    Ok((input, fallback_match(value, fallback, start, input)))
}

/// The expansion covers the whole `value ?? fallback` syntax: it starts at
/// `start`, the source where `value` begins, and ends at `end`, the source
/// right after the fallback.
fn fallback_match(value: Expr, fallback: Expr, start: &str, end: &str) -> Expr {
    let payload = FALLBACK_BINDER.to_string();
    let first = begins_at(start);
    let expanded = Expr::new(ExprKind::Match(MatchExpr {
        expr: Box::new(value),
        arms: vec![
            MatchArm {
                pattern: Pattern::Some(Box::new(Pattern::Ident(payload.clone()))),
                body: BlockExpr {
                    statements: Vec::new(),
                    expr: Some(Box::new(Expr::new(ExprKind::Ident(payload)))),
                },
            },
            MatchArm {
                pattern: Pattern::None,
                body: BlockExpr {
                    statements: Vec::new(),
                    expr: Some(Box::new(fallback)),
                },
            },
        ],
        origin: MatchOrigin::Fallback,
    }));
    grown_from(expanded, first, end)
}

/// Binder of the `Some` arm of an expanded `??`.
///
/// `$` is not an identifier character, so no source program can write this
/// name and it can never share a name with a user variable.
const FALLBACK_BINDER: &str = "fallback$payload";

/// Parse the right-hand side of `??`.
///
/// The right side is a `binary_expr` (so `a ?? b + 1` is `a ?? (b + 1)` and a
/// pipe needs parentheses), or a diverging `return`, `break`, or `continue`.
/// A directly following `??` nests to the right: `a ?? b ?? 0` is
/// `a ?? (b ?? 0)`. Any other token, including `|>`, ends the right side.
///
/// `op` is the source from the `??` this right side belongs to; a missing right
/// side is reported there.
fn fallback_rhs<'a>(op: &'a str, input: &'a str) -> ParseResult<'a, Expr> {
    let rhs_start = input;
    let (input, rhs) = match lex_token(input) {
        Ok((_, Token::Return | Token::ReturnLabel(_))) => match return_expr(input) {
            Ok(parsed) => parsed,
            Err(nom::Err::Error(_)) => return user_syntax_failure(op, FALLBACK_MISSING_RHS_ERROR),
            Err(err) => return Err(err),
        },
        Ok((after, Token::Break)) => (after, Expr::new(ExprKind::Break)),
        Ok((after, Token::Continue)) => (after, Expr::new(ExprKind::Continue)),
        _ => match binary_expr(input) {
            Ok(parsed) => parsed,
            Err(nom::Err::Error(_)) => return user_syntax_failure(op, FALLBACK_MISSING_RHS_ERROR),
            Err(err) => return Err(err),
        },
    };

    if let Ok((after_op, ())) = fallback_op(input) {
        let (input, inner) = fallback_rhs(fallback_op_start(input), after_op)?;
        return Ok((input, fallback_match(rhs, inner, rhs_start, input)));
    }
    Ok((input, rhs))
}

/// Parse the stage that follows a pipe operator and apply it to `object`.
///
/// `|>` is the multi-line spelling of every same-line application form, so a
/// stage is one of:
///
/// ```restrict
/// value |> verb                 // plain pipe
/// value |> verb { it + 1 }      // scoped verb clause: `value verb { ... }`
/// value |> { it + 1 }           // anonymous scope:    `value { ... }`
/// ```
///
/// The scoped forms elaborate to the same calls as their same-line spellings.
///
/// A stage's expressions (the pipe, or the call a scoped stage elaborates to)
/// cover the stage itself, from its `|>` to its end, not the piped object. In a
/// multi-line pipeline the failing stage is then the line a diagnostic points
/// at; the object keeps its own range. `op_start` is the source at the `|>`.
fn pipe_stage<'a>(
    op_start: &'a str,
    input: &'a str,
    op: PipeOp,
    object: &Expr,
) -> ParseResult<'a, Expr> {
    let stage_first = Some(span_between(op_start, op_start));
    if matches!(op, PipeOp::Pipe) {
        if opens_scope(input) {
            return anonymous_scope_application(input, object.clone(), stage_first);
        }

        if let Ok((after_verb, verb)) = simple_expr(input) {
            if is_scoped_verb_target(&verb)
                && !has_newline_before_next_token(after_verb)
                && opens_scope(after_verb)
            {
                return scoped_clause_suffixes(
                    after_verb,
                    grown_from(
                        Expr::new(ExprKind::Call(CallExpr {
                            function: Box::new(verb),
                            args: vec![Box::new(object.clone())],
                        })),
                        stage_first,
                        after_verb,
                    ),
                );
            }
        }
    }

    let target_start = input;
    let (input, target) = pipe_target(input)?;
    // A verb followed by an argument list on the same line is the traditional
    // call syntax; without this check the `(...)` would parse as a separate
    // expression after the pipe.
    let verb_name = match &target {
        PipeTarget::Ident(name) => Some(name.as_str()),
        PipeTarget::Expr(expr) => match &expr.kind {
            ExprKind::Ident(name) => Some(name.as_str()),
            ExprKind::FieldAccess(_, _) | ExprKind::VariantRef(_) => Some(""),
            _ => None,
        },
    };
    if let Some(name) = verb_name {
        if !has_newline_before_next_token(input)
            && matches!(lex_token(input), Ok((_, Token::LParen | Token::Unit)))
        {
            if name == "Ok" || name == "Err" {
                return user_syntax_failure(target_start, STALE_RESULT_VALUE_ERROR);
            }
            return user_syntax_failure(target_start, TRADITIONAL_CALL_ERROR);
        }
    }
    let piped = Expr::new(ExprKind::Pipe(PipeExpr {
        expr: Box::new(object.clone()),
        op,
        target,
    }));
    Ok((input, grown_from(piped, stage_first, input)))
}

/// Apply an anonymous exact-once scope to `object`.
///
/// `object { it * it }` and `object |> { it * it }` both elaborate to the
/// immediate application of a unary lambda.
///
/// `first` is the range whose start the application's own range takes: the
/// object for `object { ... }`, the `|>` for a pipe stage.
fn anonymous_scope_application<'a>(
    input: &'a str,
    object: Expr,
    first: Option<Span>,
) -> ParseResult<'a, Expr> {
    let scope_start = input;
    let (input, scope) = scoped_lambda_block(input)?;
    let ExprKind::Lambda(lambda) = &scope.kind else {
        unreachable!("scoped lambda parser must produce a lambda expression")
    };
    if lambda.params.len() != 1 {
        return user_syntax_failure(scope_start, ANONYMOUS_SCOPE_ARITY_ERROR);
    }
    let applied = Expr::new(ExprKind::Call(CallExpr {
        function: Box::new(scope),
        args: vec![Box::new(object)],
    }));
    Ok((input, grown_from(applied, first, input)))
}

/// Apply an anonymous scope to several values at once.
///
/// `(a, b) { |x, y| ... }` and `(a, b) |> { |x, y| ... }` elaborate to the
/// immediate application of a block-form lambda with one binder per value, to
/// the values in order. The scope must name its binders: there is no `it` for
/// several values, and the number of binders must equal the number of values.
///
/// `input` starts at the `{`. `tuple_start` is where the `(` of the value list
/// begins, which is where the application's own range starts.
fn multi_value_scope_application<'a>(
    input: &'a str,
    values: Vec<Expr>,
    tuple_start: &'a str,
) -> ParseResult<'a, Expr> {
    let scope_start = input;
    let (after_scope, scope) = scoped_lambda_block(input)?;
    let ExprKind::Lambda(lambda) = &scope.kind else {
        unreachable!("scoped lambda parser must produce a lambda expression")
    };
    if lambda.implicit_focus {
        return user_syntax_failure(scope_start, MULTI_VALUE_SCOPE_IMPLICIT_ERROR);
    }
    if lambda.params.is_empty() {
        return user_syntax_failure(scope_start, MULTI_VALUE_SCOPE_EMPTY_ERROR);
    }
    if lambda.params.len() != values.len() {
        return user_syntax_failure(scope_start, MULTI_VALUE_SCOPE_COUNT_ERROR);
    }
    let applied = Expr::new(ExprKind::Call(CallExpr {
        function: Box::new(scope),
        args: values.into_iter().map(Box::new).collect(),
    }));
    Ok((after_scope, spanned(applied, tuple_start, after_scope)))
}

fn pipe_target(input: &str) -> ParseResult<'_, PipeTarget> {
    alt((
        map(variant_ref_expr, |expr| PipeTarget::Expr(Box::new(expr))),
        map(ident, PipeTarget::Ident),
        map(binary_expr, |expr| PipeTarget::Expr(Box::new(expr))),
    ))(input)
}

/// The implicit label of a block given to `verb`: the verb's name, or the field
/// name of `obj.method`. A verb that is neither (a parenthesized value, say) has
/// none.
fn verb_label_of(verb: &Expr) -> Option<String> {
    match &verb.kind {
        ExprKind::Ident(name) => Some(name.clone()),
        ExprKind::FieldAccess(_, field) => Some(field.clone()),
        _ => None,
    }
}

/// Record on a block given to `verb` the implicit label that `return@verb` uses.
fn with_verb_label(mut scope: Expr, verb: &Expr) -> Expr {
    if let ExprKind::Lambda(lambda) = &mut scope.kind {
        lambda.verb_label = verb_label_of(verb);
    }
    scope
}

fn is_scoped_verb_target(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Ident(_) | ExprKind::FieldAccess(_, _))
}

// Keep this as a syntax-level over-approximation: these forms may evaluate to
// function values, while literals, records, and collections never do. Type
// checking decides whether a candidate really is callable.
fn can_be_direct_osv_verb(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Ident(_)
            | ExprKind::VariantRef(_)
            | ExprKind::FieldAccess(_, _)
            | ExprKind::Lambda(_)
            | ExprKind::Call(_)
            | ExprKind::Then(_)
            | ExprKind::Match(_)
            | ExprKind::Pipe(_)
            | ExprKind::With(_)
            | ExprKind::WithLifetime(_)
            | ExprKind::Block(_)
            | ExprKind::Await(_)
    )
}

/// Attach one or more verb-controlled scopes to a completed OSV call.
///
/// The result of each complete clause becomes the object of the next clause,
/// so `values map { ... } filter { ... }` is left associative.
fn scoped_clause_suffixes<'a>(mut input: &'a str, mut expr: Expr) -> ParseResult<'a, Expr> {
    if !matches!(&expr.kind, ExprKind::Call(_))
        || has_newline_before_next_token(input)
        || !opens_scope(input)
    {
        return Ok((input, expr));
    }

    let first = expr.span;
    let (after_scope, scope) = scoped_lambda_block(input)?;
    let ExprKind::Call(mut call) = expr.kind else {
        unreachable!("scoped clause suffix requires a completed call")
    };
    call.args
        .push(Box::new(with_verb_label(scope, &call.function)));
    expr = grown_from(Expr::new(ExprKind::Call(call)), first, after_scope);
    input = after_scope;

    while !has_newline_before_next_token(input) {
        let Ok((after_target, target)) = simple_expr(input) else {
            break;
        };
        if !is_scoped_verb_target(&target)
            || has_newline_before_next_token(after_target)
            || !opens_scope(after_target)
        {
            break;
        }

        let (after_scope, scope) = scoped_lambda_block(after_target)?;
        let first = expr.span;
        let scope = with_verb_label(scope, &target);
        expr = grown_from(
            Expr::new(ExprKind::Call(CallExpr {
                function: Box::new(target),
                args: vec![Box::new(expr), Box::new(scope)],
            })),
            first,
            after_scope,
        );
        input = after_scope;
    }

    Ok((input, expr))
}

fn call_expr(input: &str) -> ParseResult<'_, Expr> {
    alt((
        // Multiple arguments with parentheses: (a,b,c) func - OSV syntax
        |input| {
            let tuple_start = input;
            let (input, args) = delimited(
                expect_token(Token::LParen),
                separated_list0(expect_token(Token::Comma), expression),
                expect_token(Token::RParen),
            )(input)?;

            // A `[` directly after `)` indexes the parenthesized value, as in
            // `(xs)[1]`. That is read by the single-expression arm below, so a
            // lone parenthesized expression yields to it here. An argument
            // tuple is not a value and has nothing to index.
            if input.starts_with('[') {
                if args.len() >= 2 {
                    return user_syntax_failure(input, ARGUMENT_TUPLE_INDEX_ERROR);
                }
                return Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag)));
            }

            // `(a, b) |> verb` is the multi-line spelling of `(a, b) verb`.
            // An argument tuple is not a value, so the pipe only supplies its
            // verb; a single parenthesized expression stays an ordinary value
            // and is piped by `pipe_expr`.
            if args.len() >= 2 {
                if let Ok((after_op, PipeOp::Pipe)) = pipe_op(input) {
                    if opens_scope(after_op) {
                        return multi_value_scope_application(after_op, args, tuple_start);
                    }
                    let (after_verb, func) = simple_expr(after_op)?;
                    return scoped_clause_suffixes(
                        after_verb,
                        spanned(
                            Expr::new(ExprKind::Call(CallExpr {
                                function: Box::new(func),
                                args: args.into_iter().map(Box::new).collect(),
                            })),
                            tuple_start,
                            after_verb,
                        ),
                    );
                }
            }

            if has_newline_before_next_token(input) {
                return Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag)));
            }

            // A brace on the same line as the `)` opens a scope from the
            // parenthesized values: one scope from several values, or the
            // ordinary anonymous scope from one.
            if opens_scope(input) {
                if args.len() >= 2 {
                    return multi_value_scope_application(input, args, tuple_start);
                }
                // One parenthesized value is a value: `(a + b) { ... }` opens
                // the same anonymous scope as `value { ... }`.
                if let [_] = args.as_slice() {
                    let value = args.into_iter().next().expect("one value");
                    return anonymous_scope_application(input, value, begins_at(tuple_start));
                }
            }

            if let Ok((_, tok)) = lex_token(input) {
                if starts_infix_or_pipe(&tok) || matches!(tok, Token::Not) {
                    return Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag)));
                }
            }

            let (input, func) = simple_expr(input)?;
            scoped_clause_suffixes(
                input,
                spanned(
                    Expr::new(ExprKind::Call(CallExpr {
                        function: Box::new(func),
                        args: args.into_iter().map(Box::new).collect(),
                    })),
                    tuple_start,
                    input,
                ),
            )
        },
        // Single expression or OSV style
        |input| {
            let start = input;
            let (input, first) = simple_expr(input)?;

            // CRITICAL: Reject traditional function call syntax
            // The Restrict Language enforces OSV (Object-Subject-Verb) word order.
            // Traditional syntax like func(args) or obj.method(args) is FORBIDDEN.
            // Only OSV syntax is allowed: (args) func, args func, args |> func
            // Check for a following parenthesized argument list on the same line.
            // Traditional calls like `func(args)`, `func (args)`, and
            // `obj.method (args)` are rejected; calls must use OSV order.
            match &first.kind {
                ExprKind::Ident(_) | ExprKind::FieldAccess(_, _) | ExprKind::VariantRef(_)
                    if !has_newline_before_next_token(input)
                        && matches!(lex_token(input), Ok((_, Token::LParen | Token::Unit))) =>
                {
                    if matches!(&first.kind, ExprKind::Ident(name) if name == "Ok" || name == "Err")
                    {
                        return user_syntax_failure(start, STALE_RESULT_VALUE_ERROR);
                    }
                    // This is traditional syntax like func() or obj.method() - REJECT IT
                    return user_syntax_failure(start, TRADITIONAL_CALL_ERROR);
                }
                _ => {}
            }

            // Parse same-line whitespace-adjacent OSV calls. A newline ends the
            // direct OSV chain so the next line starts a fresh statement without
            // needing `;` (explicit multi-line chaining uses `|>`).
            let (input, rest) = many0(|input| {
                if has_newline_before_next_token(input) {
                    return Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag)));
                }
                // Peek at the next token
                if let Ok((_, tok)) = lex_token(input) {
                    // Don't parse if it starts with an infix operator.
                    if starts_infix_or_pipe(&tok)
                        || matches!(tok, Token::LBrace | Token::BlockLabel(_))
                    {
                        return Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag)));
                    }
                }
                let (after_expr, expr) = simple_expr(input)?;
                if can_be_direct_osv_verb(&expr) {
                    Ok((after_expr, (expr, after_expr)))
                } else {
                    Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag)))
                }
            })(input)?;

            if rest.is_empty() {
                Ok((input, first))
            } else {
                // OSV: obj subj.verb => subj.verb(obj)
                let result = rest.into_iter().fold(first, |arg, (func, after_func)| {
                    grown_from(
                        Expr::new(ExprKind::Call(CallExpr {
                            function: Box::new(func),
                            args: vec![Box::new(arg)],
                        })),
                        begins_at(start),
                        after_func,
                    )
                });
                scoped_clause_suffixes(input, result)
            }
        },
    ))(input)
}

pub fn simple_expr(input: &str) -> ParseResult<'_, Expr> {
    cast_expr(input)
}

fn cast_expr(input: &str) -> ParseResult<'_, Expr> {
    let start = input;
    let (mut input, mut expr) = unary_expr(input)?;

    while let Ok((after_as, _)) = expect_token::<'_>(Token::As)(input) {
        let (after_type, target) = parse_type(after_as)?;
        expr = grown_from(
            Expr::new(ExprKind::Cast(CastExpr {
                expr: Box::new(expr),
                target,
            })),
            begins_at(start),
            after_type,
        );
        input = after_type;
    }

    Ok((input, expr))
}

fn postfix_expr(input: &str) -> ParseResult<'_, Expr> {
    let start = input;
    let (mut input, mut expr) = atom_expr(input)?;

    // Handle postfix operations
    loop {
        // `container[index]`: the `[` must follow the value with no space, so
        // `xs [0]` keeps its meaning of a value followed by a list literal.
        if input.starts_with('[') {
            let (after_index, index) = index_suffix(input)?;
            let first = begins_at(start);
            expr = grown_from(index_get_call(expr, index), first, after_index);
            input = after_index;
            continue;
        }

        // Handle field access and other postfix operations
        let (new_input, op) = opt(alt((
            value(PostfixOp::Dot, expect_token(Token::Dot)),
            value(PostfixOp::Freeze, expect_token(Token::Freeze)),
        )))(input)?;

        match op {
            Some(PostfixOp::Dot) => {
                // Check if the next token is Clone keyword for .clone syntax
                if let Ok((_, Token::Clone)) = lex_token(new_input) {
                    // This is a .clone operation, not field access
                    let (new_input, _) = expect_token(Token::Clone)(new_input)?;
                    // Parse field updates for clone: { field1 = value1, field2 = value2, ... }
                    let (new_input, _) = expect_token(Token::LBrace)(new_input)?;
                    let (new_input, fields) =
                        separated_list0(expect_token(Token::Comma), field_init)(new_input)?;
                    let (new_input, _) = expect_token(Token::RBrace)(new_input)?;

                    let first = begins_at(start);
                    let mut clone_expr = grown_from(
                        Expr::new(ExprKind::Clone(CloneExpr {
                            base: Box::new(expr),
                            updates: RecordLit {
                                name: String::new(),
                                fields,
                            },
                        })),
                        first,
                        new_input,
                    );

                    // Check if freeze follows the clone
                    if let Ok((freeze_input, _)) = expect_token::<'_>(Token::Freeze)(new_input) {
                        clone_expr = grown_from(
                            Expr::new(ExprKind::Freeze(Box::new(clone_expr))),
                            first,
                            freeze_input,
                        );
                        input = freeze_input;
                    } else {
                        input = new_input;
                    }

                    expr = clone_expr;
                } else {
                    // Regular field access
                    let (new_input, field) = ident(new_input)?;
                    let first = begins_at(start);
                    expr = grown_from(
                        Expr::new(ExprKind::FieldAccess(Box::new(expr), field)),
                        first,
                        new_input,
                    );
                    input = new_input;
                }
            }
            Some(PostfixOp::Freeze) => {
                let first = begins_at(start);
                expr = grown_from(
                    Expr::new(ExprKind::Freeze(Box::new(expr))),
                    first,
                    new_input,
                );
                input = new_input;
            }
            None => break,
        }
    }

    Ok((input, expr))
}

/// Parse `[index]` after a value. `input` starts at the `[`.
///
/// Once the `[` is seen directly after a value it can only be an index, so a
/// missing expression or closing bracket is a committed failure.
fn index_suffix(input: &str) -> ParseResult<'_, Expr> {
    let (after_open, ()) = expect_token(Token::LBracket)(input)?;
    let (after_index, index) = match expression(after_open) {
        Ok(parsed) => parsed,
        Err(nom::Err::Error(_)) => return user_syntax_failure(input, INDEX_SYNTAX_ERROR),
        Err(err) => return Err(err),
    };
    match expect_token(Token::RBracket)(after_index) {
        Ok((rest, ())) => Ok((rest, index)),
        Err(nom::Err::Error(_)) => user_syntax_failure(input, INDEX_SYNTAX_ERROR),
        Err(err) => Err(err),
    }
}

/// Expand `container[index]` to a call of the reserved index callee.
///
/// The callee name cannot be written in source (see [`INDEX_GET_CALLEE`]); the
/// type checker and code generator replace it with the get function of the
/// container type, so affine use, evaluation order, and capture analysis are
/// those of an ordinary call.
fn index_get_call(container: Expr, index: Expr) -> Expr {
    Expr::new(ExprKind::Call(CallExpr {
        function: Box::new(Expr::new(ExprKind::Ident(INDEX_GET_CALLEE.to_string()))),
        args: vec![Box::new(container), Box::new(index)],
    }))
}

#[derive(Clone, Copy)]
enum PostfixOp {
    Dot,
    Freeze,
}

fn return_expr(input: &str) -> ParseResult<'_, Expr> {
    with_source_span(input, return_expr_unspanned)
}

/// Whether the next token starts a `return` or a `return@label`.
fn starts_return(input: &str) -> bool {
    matches!(
        lex_token(input),
        Ok((_, Token::Return | Token::ReturnLabel(_)))
    )
}

/// `return value`, `return@label value`, and the same without a value.
///
/// A value is optional exactly as for `return`: a newline, `}`, or `;` after the
/// keyword (or the label) means the return carries `()`.
fn return_expr_unspanned(input: &str) -> ParseResult<'_, Expr> {
    let (input, label) = match lex_token(input)? {
        (after, Token::Return) => (after, None),
        (after, Token::ReturnLabel(label)) => (after, Some(label)),
        _ => {
            return Err(nom::Err::Error(ParseFailure::new(input, ErrorKind::Tag)));
        }
    };
    let (input, value) = if has_newline_before_next_token(input)
        || matches!(
            lex_token(input),
            Ok((_, Token::RBrace | Token::Semicolon | Token::Eof))
        ) {
        (input, None)
    } else {
        let (input, value) = expression(input)?;
        (input, Some(Box::new(value)))
    };
    let kind = match label {
        None => ExprKind::Return(value),
        Some(label) => ExprKind::LabelledReturn(LabelledReturnExpr { label, value }),
    };
    Ok((input, Expr::new(kind)))
}

fn expression(input: &str) -> ParseResult<'_, Expr> {
    if starts_return(input) {
        return return_expr(input);
    }
    let start = input;
    let (input, expr) = then_expr(input)?;
    application_suffixes(start, input, expr)
}

/// Continue applying a completed value expression.
///
/// The lower precedence layers already handle application whose object is a
/// simple expression. This common suffix layer exists for completed control
/// expressions (`match`, `then`, and `while`) and for the result of a preceding
/// anonymous scope. It keeps all four application spellings composable:
/// direct OSV, pipe, named scoped verbs, and an anonymous exact-once scope.
///
/// `start` is the source where the whole expression began.
fn application_suffixes<'a>(
    start: &'a str,
    mut input: &'a str,
    mut expr: Expr,
) -> ParseResult<'a, Expr> {
    loop {
        if let Ok((after_op, ())) = fallback_op(input) {
            let (after_stage, stage) =
                fallback_stage(start, fallback_op_start(input), after_op, expr)?;
            expr = stage;
            input = after_stage;
            continue;
        }

        if let Ok((after_op, op)) = pipe_op(input) {
            let (after_stage, stage) = pipe_stage(input, after_op, op, &expr)?;
            expr = stage;
            input = after_stage;
            continue;
        }

        if has_newline_before_next_token(input) {
            break;
        }

        if opens_scope(input) {
            let first = begins_at(start);
            let (after_scope, applied) = anonymous_scope_application(input, expr, first)?;
            expr = applied;
            input = after_scope;
            continue;
        }

        let Ok((after_target, target)) = simple_expr(input) else {
            break;
        };
        if !can_be_direct_osv_verb(&target) {
            break;
        }

        let first = begins_at(start);
        let call = grown_from(
            Expr::new(ExprKind::Call(CallExpr {
                function: Box::new(target),
                args: vec![Box::new(expr)],
            })),
            first,
            after_target,
        );
        let (after_suffixes, completed) = scoped_clause_suffixes(after_target, call)?;
        expr = completed;
        input = after_suffixes;
    }

    Ok((input, expr))
}

#[allow(dead_code)]
fn statement(input: &str) -> ParseResult<'_, Stmt> {
    alt((
        map(bind_decl, Stmt::Binding),
        assignment_stmt,
        map(expression, |e| Stmt::Expr(Box::new(e))),
    ))(input)
}

fn assignment_stmt(input: &str) -> ParseResult<'_, Stmt> {
    let (input, name) = ident(input)?;
    let (input, _) = expect_token(Token::Assign)(input)?;
    let (input, value) = expression(input)?;
    Ok((
        input,
        Stmt::Assignment(AssignStmt {
            name,
            value: Box::new(value),
        }),
    ))
}

fn import_decl(input: &str) -> ParseResult<'_, ImportDecl> {
    let (input, _) = expect_token(Token::Import)(input)?;
    if matches!(lex_token(input), Ok((_, Token::StringLit(_)))) {
        return user_syntax_failure_unlocated(UNSUPPORTED_IMPORT_ALIAS_ERROR);
    }

    let (input, module_path) = separated_list1(expect_token(Token::Dot), ident)(input)?;

    // Check for specific imports: .{foo, bar}
    let (input, items) = if let Ok((input, _)) = expect_token(Token::Dot)(input) {
        alt((
            // import module.*
            map(expect_token(Token::Star), |_| ImportItems::All),
            // import module.{foo, bar}
            map(
                delimited(
                    expect_token(Token::LBrace),
                    separated_list0(expect_token(Token::Comma), ident),
                    expect_token(Token::RBrace),
                ),
                ImportItems::Named,
            ),
        ))(input)?
    } else {
        // import module (imports all)
        (input, ImportItems::All)
    };

    if matches!(lex_token(input), Ok((_, Token::As))) {
        return user_syntax_failure_unlocated(UNSUPPORTED_IMPORT_ALIAS_ERROR);
    }

    Ok((input, ImportDecl { module_path, items }))
}

fn export_decl(input: &str) -> ParseResult<'_, TopDecl> {
    let (input, _) = alt((expect_token(Token::Export), expect_token(Token::Pub)))(input)?;
    if matches!(lex_token(input), Ok((_, Token::Import))) {
        return user_syntax_failure_unlocated(UNSUPPORTED_RE_EXPORT_ERROR);
    }
    let (input, item) = top_decl_inner(input)?;
    if matches!(item, TopDecl::Takes(_)) {
        return user_syntax_failure_unlocated(EXPORTED_TAKES_ERROR);
    }
    Ok((
        input,
        TopDecl::Export(ExportDecl {
            item: Box::new(item),
        }),
    ))
}

fn form_method_decl(input: &str) -> ParseResult<'_, FormMethodDecl> {
    let (input, _) = expect_token(Token::Fun)(input)?;
    let (input, name) = ident(input)?;
    let (input, _) = expect_token(Token::Colon)(input)?;

    if matches!(lex_token(input), Ok((_, Token::Lt))) {
        return user_syntax_failure_unlocated(GENERIC_FORM_ERROR);
    }

    let (input, params) = delimited(
        expect_token(Token::LParen),
        separated_list0(expect_token(Token::Comma), param),
        expect_token(Token::RParen),
    )(input)?;
    let (input, _) = expect_token(Token::ThinArrow)(input)?;
    let (input, return_type) = parse_type(input)?;

    if matches!(lex_token(input), Ok((_, Token::Assign))) {
        return user_syntax_failure_unlocated(DEFAULT_FORM_METHOD_ERROR);
    }

    Ok((
        input,
        FormMethodDecl {
            name,
            params,
            return_type,
        },
    ))
}

fn form_decl(input: &str) -> ParseResult<'_, FormDecl> {
    let (input, _) = expect_token(Token::Form)(input)?;
    let (input, name) = ident(input)?;

    if matches!(lex_token(input), Ok((_, Token::Lt))) {
        return user_syntax_failure_unlocated(GENERIC_FORM_ERROR);
    }

    let (mut input, _) = expect_token(Token::LBrace)(input)?;
    let mut methods = Vec::new();
    loop {
        let (remaining, _) = skip(input)?;
        if let Ok((after_brace, _)) = expect_token::<'_>(Token::RBrace)(remaining) {
            return Ok((after_brace, FormDecl { name, methods }));
        }
        if starts_with_word(remaining, "type") {
            return user_syntax_failure_unlocated(ASSOCIATED_FORM_TYPE_ERROR);
        }

        let (remaining, method) = form_method_decl(remaining)?;
        methods.push(method);
        let (remaining, _) = opt(expect_token(Token::Comma))(remaining)?;
        input = remaining;
    }
}

fn takes_decl(input: &str) -> ParseResult<'_, TakesDecl> {
    let (input, target) = ident(input)?;

    if matches!(lex_token(input), Ok((_, Token::Lt | Token::Tilde))) {
        return user_syntax_failure_unlocated(GENERIC_TAKES_ERROR);
    }

    let (input, _) = expect_token(Token::Takes)(input)?;
    let (input, form_name) = ident(input)?;

    if matches!(lex_token(input), Ok((_, Token::Lt | Token::Tilde))) {
        return user_syntax_failure_unlocated(GENERIC_TAKES_ERROR);
    }
    if matches!(lex_token(input), Ok((_, Token::Where))) {
        return user_syntax_failure_unlocated(CONDITIONAL_TAKES_ERROR);
    }

    let (mut input, _) = expect_token(Token::LBrace)(input)?;
    let mut functions = Vec::new();
    loop {
        let (remaining, _) = skip(input)?;
        if let Ok((after_brace, _)) = expect_token::<'_>(Token::RBrace)(remaining) {
            return Ok((
                after_brace,
                TakesDecl {
                    target,
                    form_name,
                    functions,
                },
            ));
        }
        if starts_with_word(remaining, "type") {
            return user_syntax_failure_unlocated(ASSOCIATED_FORM_TYPE_ERROR);
        }

        let (remaining, function) = fun_decl(remaining)?;
        functions.push(function);
        input = remaining;
    }
}

fn top_decl_inner(input: &str) -> ParseResult<'_, TopDecl> {
    alt((
        map(form_decl, TopDecl::Form),
        map(enum_decl, TopDecl::Enum),
        map(fun_decl, TopDecl::Function),
        map(record_decl, TopDecl::Record),
        map(impl_block, TopDecl::Impl),
        map(context_decl, TopDecl::Context),
        map(bind_decl, TopDecl::Binding),
        map(takes_decl, TopDecl::Takes),
    ))(input)
}

pub fn top_decl(input: &str) -> ParseResult<'_, TopDecl> {
    // Skip whitespace/comments before parsing a top-level declaration
    let (input, _) = skip(input)?;

    // Try export_decl first, but if it fails, make sure we have the right input
    match export_decl(input) {
        Ok(result) => Ok(result),
        Err(e @ nom::Err::Failure(_)) => Err(e),
        Err(_) => {
            // export_decl failed, try top_decl_inner with the original input
            top_decl_inner(input)
        }
    }
}

pub fn parse_program(input: &str) -> ParseResult<'_, Program> {
    // Skip leading whitespace/comments first
    let (input, _) = skip(input)?;
    let (input, imports) = many0(import_decl)(input)?;

    // Parse declarations
    let mut remaining = input;
    let mut declarations = Vec::new();

    loop {
        // Skip any whitespace/comments first
        let (rest, _) = skip(remaining)?;

        // If nothing left after skipping whitespace, we're done
        if rest.is_empty() {
            remaining = rest;
            break;
        }

        if starts_with_let_binding(rest) {
            return user_syntax_failure(rest, STALE_LET_ERROR);
        }
        if starts_with_if_parens(rest) {
            return user_syntax_failure(rest, STALE_IF_ERROR);
        }
        if starts_with_val_mut(rest) {
            return user_syntax_failure(rest, STALE_VAL_MUT_ERROR);
        }

        // Try to parse a declaration
        match top_decl(rest) {
            Ok((rest2, decl)) => {
                declarations.push(decl);
                remaining = rest2;
            }
            Err(e @ nom::Err::Failure(_)) => return Err(e),
            Err(e) => {
                // If we've made some progress but failed to parse a declaration,
                // and there's still non-whitespace content, this is a parse error
                // (e.g., traditional function call syntax in a function body)
                if !declarations.is_empty() && !rest.trim().is_empty() {
                    return Err(e);
                }

                // Special case: if we have non-whitespace content that looks like
                // it should be a declaration but fails to parse, propagate the error
                // This catches cases like functions with traditional syntax
                let trimmed = rest.trim();
                if !trimmed.is_empty() {
                    // Check if it starts with declaration keywords
                    if trimmed.starts_with("fun ")
                        || trimmed.starts_with("record ")
                        || trimmed.starts_with("enum ")
                        || trimmed.starts_with("form ")
                        || trimmed.starts_with("takes ")
                        || trimmed.starts_with("impl ")
                        || trimmed.starts_with("context ")
                        || trimmed.starts_with("val ")
                        || trimmed.starts_with("import ")
                        || trimmed.starts_with("export ")
                        || trimmed.starts_with("pub ")
                    {
                        return Err(e);
                    }
                }

                // If we haven't parsed anything yet, we can safely stop
                remaining = rest;
                break;
            }
        }
    }

    let mut program = Program {
        imports,
        declarations,
    };
    // Number expression nodes once the full program structure is known, so
    // downstream stages can key per-node facts by stable NodeId.
    assign_node_ids(&mut program);

    Ok((remaining, program))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::LabelError;

    #[test]
    fn test_record_decl() {
        let input = "record Enemy { hp: Int32, atk: Int32 }";
        let (_, decl) = record_decl(input).unwrap();
        assert_eq!(decl.name, "Enemy");
        assert_eq!(decl.fields.len(), 2);
    }

    #[test]
    fn test_enum_decl_accepts_nullary_and_payload_variants() {
        let input = r#"enum CheckoutError {
            InvalidSku
            PaymentDeclined(String),
            RetryAfter(Result<Int32, String>),
        }"#;
        let (remaining, decl) = enum_decl(input).unwrap();

        assert!(remaining.trim().is_empty());
        assert_eq!(decl.name, "CheckoutError");
        assert_eq!(
            decl.variants,
            vec![
                EnumVariantDecl {
                    name: "InvalidSku".to_string(),
                    payload: None,
                },
                EnumVariantDecl {
                    name: "PaymentDeclined".to_string(),
                    payload: Some(Type::Named("String".to_string())),
                },
                EnumVariantDecl {
                    name: "RetryAfter".to_string(),
                    payload: Some(Type::Generic(
                        "Result".to_string(),
                        vec![
                            Type::Named("Int32".to_string()),
                            Type::Named("String".to_string()),
                        ],
                    )),
                },
            ]
        );
    }

    #[test]
    fn test_enum_decl_requires_at_least_one_variant() {
        assert!(enum_decl("enum Empty {}").is_err());
    }

    #[test]
    fn test_enum_decl_rejects_generics_and_multiple_payloads() {
        assert!(enum_decl("enum Generic<T> { Value(T) }").is_err());
        assert!(enum_decl("enum PairLike { Pair(Int32, String) }").is_err());
    }

    #[test]
    fn test_pub_enum_is_an_exported_top_decl() {
        let (remaining, program) =
            parse_program("pub enum Status { Ready, Failed(String) }").unwrap();
        assert!(remaining.trim().is_empty());

        let TopDecl::Export(export) = &program.declarations[0] else {
            panic!("expected exported enum");
        };
        let TopDecl::Enum(enum_decl) = export.item.as_ref() else {
            panic!("expected enum declaration");
        };
        assert_eq!(enum_decl.name, "Status");
        assert_eq!(enum_decl.variants.len(), 2);
    }

    #[test]
    fn test_form_takes_and_of_constraints_parse() {
        let source = r#"
            pub form Showable {
                fun show: (self: Self) -> String
            }

            form Comparable {
                fun compare: (self: Self, other: Self) -> Int32
            }

            record Widget { label: String }

            Widget takes Showable {
                fun show: (self: Widget) -> String = { self.label }
            }

            fun render: <T of Showable + Comparable>(value: T) -> String = {
                (value) show
            }
        "#;
        let (remaining, program) = parse_program(source).unwrap();
        assert!(remaining.trim().is_empty());

        let TopDecl::Export(export) = &program.declarations[0] else {
            panic!("expected public form");
        };
        let TopDecl::Form(showable) = export.item.as_ref() else {
            panic!("expected form declaration");
        };
        assert_eq!(showable.name, "Showable");
        assert_eq!(showable.methods.len(), 1);
        assert_eq!(showable.methods[0].name, "show");
        assert_eq!(showable.methods[0].params[0].name, "self");
        assert_eq!(
            showable.methods[0].return_type,
            Type::Named("String".to_string())
        );

        let TopDecl::Takes(takes) = &program.declarations[3] else {
            panic!("expected takes declaration");
        };
        assert_eq!(takes.target, "Widget");
        assert_eq!(takes.form_name, "Showable");
        assert_eq!(takes.functions.len(), 1);
        assert_eq!(takes.functions[0].name, "show");

        let TopDecl::Function(render) = &program.declarations[4] else {
            panic!("expected constrained function");
        };
        assert_eq!(
            render.type_params[0].of_forms,
            vec!["Showable".to_string(), "Comparable".to_string()]
        );
    }

    #[test]
    fn test_takes_bodies_receive_dense_node_ids() {
        let (_, program) = parse_program(
            r#"
                form Showable { fun show: (self: Self) -> String }
                record Widget { label: String }
                Widget takes Showable {
                    fun show: (self: Widget) -> String = { self.label }
                }
            "#,
        )
        .unwrap();

        let ids = collect_node_ids(&program);
        assert!(!ids.is_empty());
        assert_eq!(ids, (0..ids.len() as u32).map(NodeId).collect::<Vec<_>>());
    }

    #[test]
    fn test_initial_form_slice_rejects_deferred_features() {
        let generic_form =
            parse_program("form Showable<T> { fun show: (self: Self) -> String }").unwrap_err();
        assert!(matches!(
            generic_form,
            nom::Err::Failure(error) if error.message == Some(GENERIC_FORM_ERROR)
        ));

        let associated = parse_program("form Iterable { type Item }").unwrap_err();
        assert!(matches!(
            associated,
            nom::Err::Failure(error) if error.message == Some(ASSOCIATED_FORM_TYPE_ERROR)
        ));

        let default_method =
            parse_program("form Showable { fun show: (self: Self) -> String = { \"default\" } }")
                .unwrap_err();
        assert!(matches!(
            default_method,
            nom::Err::Failure(error) if error.message == Some(DEFAULT_FORM_METHOD_ERROR)
        ));

        let generic_takes = parse_program(
            "Widget<T> takes Showable { fun show: (self: Widget) -> String = { \"x\" } }",
        )
        .unwrap_err();
        assert!(matches!(
            generic_takes,
            nom::Err::Failure(error) if error.message == Some(GENERIC_TAKES_ERROR)
        ));

        let conditional = parse_program(
            "Widget takes Showable where T of Other { fun show: (self: Widget) -> String = { \"x\" } }",
        )
        .unwrap_err();
        assert!(matches!(
            conditional,
            nom::Err::Failure(error) if error.message == Some(CONDITIONAL_TAKES_ERROR)
        ));

        let public_takes = parse_program(
            "pub Widget takes Showable { fun show: (self: Widget) -> String = { \"x\" } }",
        )
        .unwrap_err();
        assert!(matches!(
            public_takes,
            nom::Err::Failure(error) if error.message == Some(EXPORTED_TAKES_ERROR)
        ));
    }

    #[test]
    fn test_qualified_variant_expression_ref() {
        let (remaining, expr) = simple_expr("CheckoutError::InvalidSku").unwrap();
        assert!(remaining.trim().is_empty());
        assert_eq!(
            expr.kind,
            ExprKind::VariantRef(VariantPath {
                enum_name: "CheckoutError".to_string(),
                variant_name: "InvalidSku".to_string(),
            })
        );
    }

    #[test]
    fn test_osv_variant_constructors() {
        let (remaining, nullary) = call_expr("() CheckoutError::InvalidSku").unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Call(nullary) = nullary.kind else {
            panic!("expected nullary OSV constructor call");
        };
        assert!(nullary.args.is_empty());
        assert!(matches!(
            nullary.function.kind,
            ExprKind::VariantRef(VariantPath { ref enum_name, ref variant_name })
                if enum_name == "CheckoutError" && variant_name == "InvalidSku"
        ));

        let (remaining, payload) =
            call_expr(r#"("declined") CheckoutError::PaymentDeclined"#).unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Call(payload) = payload.kind else {
            panic!("expected payload OSV constructor call");
        };
        assert_eq!(payload.args.len(), 1);
        assert!(matches!(
            payload.function.kind,
            ExprKind::VariantRef(VariantPath { ref enum_name, ref variant_name })
                if enum_name == "CheckoutError" && variant_name == "PaymentDeclined"
        ));

        let (remaining, piped) =
            pipe_expr(r#""declined" |> CheckoutError::PaymentDeclined"#).unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Pipe(piped) = piped.kind else {
            panic!("expected pipe constructor call");
        };
        assert!(matches!(
            piped.target,
            PipeTarget::Expr(target)
                if matches!(target.kind,
                    ExprKind::VariantRef(VariantPath { ref enum_name, ref variant_name })
                        if enum_name == "CheckoutError" && variant_name == "PaymentDeclined")
        ));
    }

    #[test]
    fn test_scoped_osv_clause_desugars_implicit_focus() {
        let (remaining, expr) = call_expr("values map { it + 1 }").unwrap();
        assert!(remaining.trim().is_empty());

        let ExprKind::Call(call) = expr.kind else {
            panic!("expected scoped map clause to elaborate to a call");
        };
        assert_eq!(call.args.len(), 2);
        assert!(matches!(call.function.kind, ExprKind::Ident(ref name) if name == "map"));
        assert!(matches!(call.args[0].kind, ExprKind::Ident(ref name) if name == "values"));

        let ExprKind::Lambda(lambda) = &call.args[1].kind else {
            panic!("expected scoped map body to elaborate to a lambda");
        };
        assert!(lambda.implicit_focus);
        assert_eq!(lambda.params.len(), 1);
        assert_eq!(lambda.params[0].name, "it");
        assert!(matches!(lambda.body.kind, ExprKind::Block(_)));
    }

    #[test]
    fn test_scoped_osv_clause_reuses_explicit_lambda_binders() {
        let source = "(values, 0) fold { |total, value| total + value }";
        let (remaining, expr) = call_expr(source).unwrap();
        assert!(remaining.trim().is_empty());

        let ExprKind::Call(call) = expr.kind else {
            panic!("expected scoped fold clause to elaborate to a call");
        };
        assert_eq!(call.args.len(), 3);
        let ExprKind::Lambda(lambda) = &call.args[2].kind else {
            panic!("expected scoped fold body to elaborate to a lambda");
        };
        assert!(!lambda.implicit_focus);
        assert_eq!(
            lambda
                .params
                .iter()
                .map(|param| param.name.as_str())
                .collect::<Vec<_>>(),
            vec!["total", "value"]
        );
        assert!(matches!(lambda.body.kind, ExprKind::Block(_)));
    }

    #[test]
    fn test_scoped_osv_clauses_chain_left_associatively() {
        let source = "values map { it + 1 } filter { it > 2 }";
        let (remaining, expr) = call_expr(source).unwrap();
        assert!(remaining.trim().is_empty());

        let ExprKind::Call(filter_call) = expr.kind else {
            panic!("expected outer filter call");
        };
        assert!(matches!(filter_call.function.kind, ExprKind::Ident(ref name) if name == "filter"));
        assert_eq!(filter_call.args.len(), 2);
        assert!(
            matches!(filter_call.args[0].kind, ExprKind::Call(ref map_call)
            if matches!(map_call.function.kind, ExprKind::Ident(ref name) if name == "map"))
        );
        assert!(matches!(filter_call.args[1].kind, ExprKind::Lambda(_)));
    }

    #[test]
    fn test_completed_match_result_continues_with_direct_osv_and_pipe() {
        let source = "ready match { true => { 1 } false => { 0 } } print";
        let (remaining, direct) = expression(source).unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Call(call) = direct.kind else {
            panic!("expected the completed match result to become the call object");
        };
        assert!(matches!(call.function.kind, ExprKind::Ident(ref name) if name == "print"));
        assert!(matches!(call.args[0].kind, ExprKind::Match(_)));

        let source = "ready match { true => { 1 } false => { 0 } } |> print";
        let (remaining, piped) = expression(source).unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Pipe(pipe) = piped.kind else {
            panic!("expected the completed match result to become the pipe object");
        };
        assert!(matches!(pipe.expr.kind, ExprKind::Match(_)));
        assert!(matches!(pipe.target, PipeTarget::Ident(ref name) if name == "print"));

        let source = "ready match { true => { values } false => { fallback } } map { it + 1 }";
        let (remaining, scoped) = expression(source).unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Call(map_call) = scoped.kind else {
            panic!("expected the completed match result to feed a named scoped verb");
        };
        assert!(matches!(map_call.function.kind, ExprKind::Ident(ref name) if name == "map"));
        assert!(matches!(map_call.args[0].kind, ExprKind::Match(_)));
        assert!(matches!(map_call.args[1].kind, ExprKind::Lambda(_)));
    }

    #[test]
    fn test_completed_match_result_continues_with_anonymous_scope() {
        let source = "ready match { true => { 1 } false => { 0 } } { it + 1 }";
        let (remaining, implicit) = expression(source).unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Call(call) = implicit.kind else {
            panic!("expected anonymous scope to elaborate to an immediate lambda call");
        };
        assert!(matches!(call.args[0].kind, ExprKind::Match(_)));
        let ExprKind::Lambda(lambda) = &call.function.kind else {
            panic!("expected anonymous scope to be the call function");
        };
        assert!(lambda.implicit_focus);
        assert_eq!(lambda.params[0].name, "it");

        let source = "ready match { true => { 1 } false => { 0 } } { |value| value + 1 }";
        let (remaining, explicit) = expression(source).unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Call(call) = explicit.kind else {
            panic!("expected explicit anonymous scope to elaborate to a call");
        };
        let ExprKind::Lambda(lambda) = &call.function.kind else {
            panic!("expected explicit anonymous scope to be the call function");
        };
        assert!(!lambda.implicit_focus);
        assert_eq!(lambda.params[0].name, "value");
    }

    #[test]
    fn test_completed_block_result_continues_with_anonymous_scope() {
        let source = "{ 41 } { |value| value + 1 }";
        let (remaining, expr) = expression(source).unwrap();
        assert!(remaining.trim().is_empty());

        let ExprKind::Call(call) = expr.kind else {
            panic!("expected a completed block to feed an anonymous scope");
        };
        assert!(matches!(call.function.kind, ExprKind::Lambda(_)));
        assert!(matches!(call.args[0].kind, ExprKind::Block(_)));
    }

    #[test]
    fn test_named_and_anonymous_scope_results_compose_left_associatively() {
        let source = "values map { it + 1 } { |mapped| mapped print }";
        let (remaining, expr) = expression(source).unwrap();
        assert!(remaining.trim().is_empty());

        let ExprKind::Call(anonymous_call) = expr.kind else {
            panic!("expected an outer anonymous-scope call");
        };
        assert!(matches!(anonymous_call.function.kind, ExprKind::Lambda(_)));
        assert!(
            matches!(anonymous_call.args[0].kind, ExprKind::Call(ref map_call)
            if matches!(map_call.function.kind, ExprKind::Ident(ref name) if name == "map"))
        );
    }

    fn parse_complete_expression(source: &str) -> Expr {
        let (remaining, expr) = expression(source).unwrap();
        assert!(
            remaining.trim().is_empty(),
            "unparsed input after `{source}`: {remaining:?}"
        );
        expr
    }

    /// Debug form of an expression with node ids erased and `??` expansions
    /// shown as the plain `match` they stand for.
    fn shape(expr: &Expr) -> String {
        // The expansion's binder cannot be written in source, so the explicit
        // `match` texts below use an ordinary name in its place.
        let debug = format!("{expr:?}")
            .replace("origin: Fallback", "origin: Source")
            .replace(FALLBACK_BINDER, "fallback_payload");
        let mut out = String::new();
        let mut rest = debug.as_str();
        while let Some(at) = rest.find("NodeId(") {
            out.push_str(&rest[..at]);
            let tail = &rest[at..];
            let close = tail.find(')').unwrap();
            rest = &tail[close + 1..];
        }
        out.push_str(rest);
        out
    }

    fn fallback_match_text(value: &str, fallback: &str) -> String {
        format!(
            "{value} match {{ Some(fallback_payload) => {{ fallback_payload }} None => {{ {fallback} }} }}"
        )
    }

    fn assert_same_shape(left: &str, right: &str) {
        assert_eq!(
            shape(&parse_complete_expression(left)),
            shape(&parse_complete_expression(right)),
            "`{left}` should parse like `{right}`"
        );
    }

    #[test]
    fn test_fallback_expands_to_an_option_match() {
        assert_same_shape("opt ?? 0", &fallback_match_text("opt", "0"));
        assert_same_shape("opt ?? -1", &fallback_match_text("opt", "-1"));
        let expr = parse_complete_expression("opt ?? 0");
        let ExprKind::Match(expansion) = expr.kind else {
            panic!("`??` must expand to a match");
        };
        assert_eq!(expansion.origin, MatchOrigin::Fallback);
        let source = parse_complete_expression("opt match { Some(v) => { v } None => { 0 } }");
        let ExprKind::Match(written) = source.kind else {
            panic!("expected a written match");
        };
        assert_eq!(written.origin, MatchOrigin::Source);
    }

    #[test]
    fn test_fallback_is_a_pipe_stage_with_the_pipe_precedence() {
        // `a |> f ?? 0 |> g` is `((a |> f) ?? 0) |> g`.
        assert_same_shape("a |> f ?? 0 |> g", "(a |> f ?? 0) |> g");
        assert_same_shape(
            "(a |> f ?? 0) |> g",
            &format!("({}) |> g", fallback_match_text("a |> f", "0")),
        );
        // The pipe binds a whole `binary_expr` on its left.
        assert_same_shape(
            "1 + 2 |> wrap ?? 0",
            &fallback_match_text("(1 + 2) |> wrap", "0"),
        );
        assert_same_shape("(a, b) |> f ?? 0", &fallback_match_text("(a, b) |> f", "0"));
        assert_same_shape("(a, b) f ?? 0", &fallback_match_text("(a, b) f", "0"));
    }

    #[test]
    fn test_fallback_right_side_is_a_binary_expression() {
        assert_same_shape("a ?? b + 1", &fallback_match_text("a", "b + 1"));
        assert_same_shape("a ?? b + 1 > 2", &fallback_match_text("a", "b + 1 > 2"));
        assert_same_shape("a ?? (x, 1) add", &fallback_match_text("a", "(x, 1) add"));
        assert_same_shape(
            "a ?? (key |> load)",
            &fallback_match_text("a", "key |> load"),
        );
        // A bare pipe does not belong to the right side.
        assert_same_shape("a ?? key |> load", "(a ?? key) |> load");
    }

    #[test]
    fn test_chained_fallbacks_nest_to_the_right() {
        let inner = fallback_match_text("b", "0");
        assert_same_shape("a ?? b ?? 0", &fallback_match_text("a", &inner));
        assert_same_shape("a ?? (b ?? 0)", &fallback_match_text("a", &inner));
        let three = fallback_match_text("b", &fallback_match_text("c", "0"));
        assert_same_shape("a ?? b ?? c ?? 0", &fallback_match_text("a", &three));
        // A pipe ends the right side: `a ?? b |> f ?? c` is `((a ?? b) |> f) ?? c`.
        assert_same_shape(
            "a ?? b |> f ?? c",
            &fallback_match_text(&format!("({}) |> f", fallback_match_text("a", "b")), "c"),
        );
    }

    #[test]
    fn test_fallback_right_side_may_diverge() {
        assert_same_shape(
            "opt ?? return \"missing\" Result::Err",
            &fallback_match_text("opt", "return \"missing\" Result::Err"),
        );
        assert_same_shape(
            "{ opt ?? return }",
            &format!("{{ {} }}", fallback_match_text("opt", "return")),
        );
        assert_same_shape("opt ?? break", &fallback_match_text("opt", "break"));
        assert_same_shape("opt ?? continue", &fallback_match_text("opt", "continue"));
    }

    #[test]
    fn test_fallback_continues_across_lines_like_a_pipe() {
        assert_same_shape(
            "raw\n|> string_trim\n|> string_parse_int\n?? 8080\n|> clamp_port",
            "raw |> string_trim |> string_parse_int ?? 8080 |> clamp_port",
        );
        assert_same_shape("opt\n    ?? 0", "opt ?? 0");
        // The fallback value itself may sit on the next line.
        assert_same_shape("opt ??\n    0", "opt ?? 0");
    }

    #[test]
    fn test_fallback_follows_a_completed_control_expression() {
        let expr = parse_complete_expression("x match { Some(v) => { v } None => { 1 } } ?? 0");
        let ExprKind::Match(outer) = expr.kind else {
            panic!("expected a `??` expansion");
        };
        assert_eq!(outer.origin, MatchOrigin::Fallback);
        let ExprKind::Match(inner) = &outer.expr.kind else {
            panic!("expected the written match on the left");
        };
        assert_eq!(inner.origin, MatchOrigin::Source);
    }

    #[test]
    fn test_fallback_without_a_right_side_is_a_syntax_error() {
        for source in ["x ??", "x ?? }", "x ?? ;", "(x ??)"] {
            match expression(source) {
                Err(nom::Err::Failure(err)) => assert_eq!(
                    err.message,
                    Some(FALLBACK_MISSING_RHS_ERROR),
                    "wrong failure for `{source}`"
                ),
                other => panic!("`{source}` must fail with the `??` message, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_pipe_spells_scoped_verb_clause_across_lines() {
        assert_eq!(
            parse_complete_expression("values\n    |> map { it + 1 }"),
            parse_complete_expression("values map { it + 1 }"),
        );
        assert_eq!(
            parse_complete_expression("values\n    |> map { it + 1 } filter { it > 2 }"),
            parse_complete_expression("values map { it + 1 } filter { it > 2 }"),
        );
        assert_eq!(
            parse_complete_expression("values\n    |> map { it + 1 }\n    |> filter { it > 2 }"),
            parse_complete_expression("values map { it + 1 } filter { it > 2 }"),
        );
    }

    #[test]
    fn test_pipe_spells_anonymous_scope_across_lines() {
        assert_eq!(
            parse_complete_expression("value\n    |> { it * it }"),
            parse_complete_expression("value { it * it }"),
        );
        assert_eq!(
            parse_complete_expression("values map { it + 1 }\n    |> { |mapped| mapped print }"),
            parse_complete_expression("values map { it + 1 } { |mapped| mapped print }"),
        );
    }

    #[test]
    fn test_pipe_spells_argument_tuple_call_across_lines() {
        assert_eq!(
            parse_complete_expression("(left, right)\n    |> add"),
            parse_complete_expression("(left, right) add"),
        );
        assert_eq!(
            parse_complete_expression("(values, 0)\n    |> fold { |sum, value| sum + value }"),
            parse_complete_expression("(values, 0) fold { |sum, value| sum + value }"),
        );
        assert_eq!(
            parse_complete_expression("(left, right) |> add |> double"),
            parse_complete_expression("((left, right) add) |> double"),
        );
    }

    #[test]
    fn test_scope_stage_opens_where_a_second_argument_appears() {
        let expr =
            parse_complete_expression("values\n    |> map { it + 1 }\n    |> { (it, 0) |> fold { |sum, value| sum + value } }");

        let ExprKind::Call(anonymous_call) = expr.kind else {
            panic!("expected the final stage to be an anonymous scope");
        };
        let ExprKind::Lambda(scope) = &anonymous_call.function.kind else {
            panic!("expected an anonymous scope lambda");
        };
        assert!(scope.implicit_focus);
        assert!(
            matches!(anonymous_call.args[0].kind, ExprKind::Call(ref map_call)
            if matches!(map_call.function.kind, ExprKind::Ident(ref name) if name == "map"))
        );
    }

    #[test]
    fn test_plain_pipe_stages_stay_pipe_expressions() {
        assert!(matches!(
            parse_complete_expression("value |> increment").kind,
            ExprKind::Pipe(_)
        ));
        assert!(matches!(
            parse_complete_expression("(value) |> increment").kind,
            ExprKind::Pipe(_)
        ));
        // A brace on the next line is a new statement, not a scope.
        let (remaining, expr) = expression("value |> increment\n{ 1 }").unwrap();
        assert!(matches!(expr.kind, ExprKind::Pipe(_)));
        assert!(remaining.trim_start().starts_with('{'));
    }

    #[test]
    fn test_pipe_scope_stage_rejects_wrong_binder_count() {
        for source in [
            "value |> { || 1 }",
            "value |> { |left, right| left + right }",
        ] {
            let Err(nom::Err::Failure(error)) = expression(source) else {
                panic!("expected an anonymous-scope arity failure for `{source}`");
            };
            assert_eq!(error.message, Some(ANONYMOUS_SCOPE_ARITY_ERROR));
        }
    }

    #[test]
    fn test_argument_tuple_cannot_open_anonymous_scope() {
        // An argument tuple opens a scope only when the scope names one
        // binder per value. The implicit `it` is rejected.
        for source in ["(left, right) |> { it }", "(left, right) { it }"] {
            let Err(nom::Err::Failure(error)) = expression(source) else {
                panic!("expected a multi-value scope failure for `{source}`");
            };
            assert_eq!(error.message, Some(MULTI_VALUE_SCOPE_IMPLICIT_ERROR));
        }
    }

    fn multi_value_scope_parts(source: &str) -> (Vec<String>, usize) {
        let expr = parse_complete_expression(source);
        let ExprKind::Call(call) = &expr.kind else {
            panic!("`{source}` should elaborate to a call, got {:?}", expr.kind);
        };
        let ExprKind::Lambda(lambda) = &call.function.kind else {
            panic!("`{source}` should apply a lambda");
        };
        assert!(lambda.block_form, "the scope is a block-form lambda");
        assert!(!lambda.implicit_focus);
        (
            lambda.params.iter().map(|p| p.name.clone()).collect(),
            call.args.len(),
        )
    }

    #[test]
    fn test_several_values_open_one_scope_in_both_spellings() {
        for source in [
            "(left, right) { |x, y| x }",
            "(left, right) |> { |x, y| x }",
            "(left, right)\n    |> { |x, y| x }",
        ] {
            assert_eq!(
                multi_value_scope_parts(source),
                (vec!["x".to_string(), "y".to_string()], 2),
                "{source}"
            );
        }
        assert_eq!(multi_value_scope_parts("(a, b, c) { |x, y, z| x }").1, 3);
        assert_eq!(multi_value_scope_parts("(a, b, c) |> { |x, y, z| x }").1, 3);
    }

    #[test]
    fn test_multi_value_scope_elaborates_to_the_same_call_in_both_spellings() {
        let strip = |expr: Expr| {
            let ExprKind::Call(call) = expr.kind else {
                panic!("expected a call");
            };
            (
                call.function.kind,
                call.args.into_iter().map(|a| a.kind).collect::<Vec<_>>(),
            )
        };
        let same_line = strip(parse_complete_expression("(a, b) { |x, y| x }"));
        let piped = strip(parse_complete_expression("(a, b) |> { |x, y| x }"));
        assert_eq!(same_line, piped);
    }

    #[test]
    fn test_multi_value_scope_rejects_wrong_headers() {
        let cases = [
            ("(a, b) { |x| x }", MULTI_VALUE_SCOPE_COUNT_ERROR),
            ("(a, b) { |x, y, z| x }", MULTI_VALUE_SCOPE_COUNT_ERROR),
            ("(a, b) |> { |x| x }", MULTI_VALUE_SCOPE_COUNT_ERROR),
            ("(a, b, c) |> { |x, y| x }", MULTI_VALUE_SCOPE_COUNT_ERROR),
            ("(a, b) { it }", MULTI_VALUE_SCOPE_IMPLICIT_ERROR),
            ("(a, b) |> { it }", MULTI_VALUE_SCOPE_IMPLICIT_ERROR),
            ("(a, b) { 1 }", MULTI_VALUE_SCOPE_IMPLICIT_ERROR),
            ("(a, b) { || 1 }", MULTI_VALUE_SCOPE_EMPTY_ERROR),
            ("(a, b) |> { || 1 }", MULTI_VALUE_SCOPE_EMPTY_ERROR),
        ];
        for (source, message) in cases {
            let Err(nom::Err::Failure(error)) = expression(source) else {
                panic!("expected a multi-value scope failure for `{source}`");
            };
            assert_eq!(error.message, Some(message), "{source}");
        }
    }

    #[test]
    fn test_multi_value_scope_error_is_located_at_the_scope() {
        let source = "(a, b) { |x| x }";
        let Err(nom::Err::Failure(error)) = expression(source) else {
            panic!("expected a failure");
        };
        assert_eq!(error.input, &source[7..]);
    }

    #[test]
    fn test_one_parenthesized_value_opens_the_same_scope_in_both_spellings() {
        let strip = |expr: Expr| {
            let ExprKind::Call(call) = expr.kind else {
                panic!("expected a call");
            };
            (
                call.function.kind,
                call.args.into_iter().map(|a| a.kind).collect::<Vec<_>>(),
            )
        };
        let same_line = strip(parse_complete_expression("(a + b) { it }"));
        let piped = strip(parse_complete_expression("(a + b) |> { it }"));
        assert_eq!(same_line, piped);
        let ExprKind::Lambda(lambda) = &same_line.0 else {
            panic!("expected a lambda scope");
        };
        assert!(lambda.implicit_focus && lambda.block_form);
        assert_eq!(same_line.1.len(), 1);

        // The same shape as a scope opened from a plain name.
        let plain = strip(parse_complete_expression("value { it }"));
        assert_eq!(plain.0, same_line.0);
    }

    #[test]
    fn test_one_parenthesized_value_takes_one_named_binder() {
        let expr = parse_complete_expression("(a) { |x| x }");
        let ExprKind::Call(call) = &expr.kind else {
            panic!("expected a call");
        };
        let ExprKind::Lambda(lambda) = &call.function.kind else {
            panic!("expected a lambda scope");
        };
        assert_eq!(lambda.params.len(), 1);
        assert!(!lambda.implicit_focus && lambda.block_form);
        let piped = parse_complete_expression("(a) |> { |x| x }");
        let ExprKind::Call(piped_call) = &piped.kind else {
            panic!("expected a call");
        };
        assert_eq!(piped_call.function.kind, call.function.kind);
    }

    #[test]
    fn test_one_parenthesized_value_rejects_other_headers() {
        for source in [
            "(a + b) { |x, y| x }",
            "(a + b) |> { |x, y| x }",
            "(a + b) { || 1 }",
        ] {
            let Err(nom::Err::Failure(error)) = expression(source) else {
                panic!("expected an anonymous-scope arity failure for `{source}`");
            };
            assert_eq!(error.message, Some(ANONYMOUS_SCOPE_ARITY_ERROR), "{source}");
        }
    }

    #[test]
    fn test_brace_after_one_parenthesized_value_on_the_next_line_is_a_new_statement() {
        let (remaining, expr) = expression("(a + b)\n{ it }").unwrap();
        assert!(!matches!(expr.kind, ExprKind::Call(_)));
        assert!(remaining.trim_start().starts_with('{'));
    }

    #[test]
    fn test_argument_tuple_verbs_are_unchanged() {
        let expr = parse_complete_expression("(values, 0) fold { |sum, value| sum + value }");
        let ExprKind::Call(call) = &expr.kind else {
            panic!("expected a call");
        };
        assert!(matches!(&call.function.kind, ExprKind::Ident(name) if name == "fold"));
        assert_eq!(call.args.len(), 3);
        let piped = parse_complete_expression("(values, 0) |> fold { |sum, value| sum + value }");
        let ExprKind::Call(call) = &piped.kind else {
            panic!("expected a call");
        };
        assert!(matches!(&call.function.kind, ExprKind::Ident(name) if name == "fold"));
        assert_eq!(call.args.len(), 3);
    }

    #[test]
    fn test_multi_value_scope_result_continues_left_to_right() {
        // Into a pipe stage.
        let piped = parse_complete_expression("(a, b) { |x, y| x } |> show");
        assert!(matches!(piped.kind, ExprKind::Pipe(_)));
        // Into a scoped verb clause.
        let clause = parse_complete_expression("(a, b) { |x, y| [x, y] } map { it }");
        let ExprKind::Call(call) = &clause.kind else {
            panic!("expected a call");
        };
        assert!(matches!(&call.function.kind, ExprKind::Ident(name) if name == "map"));
        assert!(matches!(&call.args[0].kind, ExprKind::Call(_)));
        // Into another scope.
        let chained = parse_complete_expression("(a, b) { |x, y| x } { |r| r }");
        let ExprKind::Call(outer) = &chained.kind else {
            panic!("expected a call");
        };
        assert!(matches!(&outer.function.kind, ExprKind::Lambda(_)));
        assert!(matches!(&outer.args[0].kind, ExprKind::Call(_)));
    }

    #[test]
    fn test_argument_tuple_is_still_not_a_value() {
        // A brace on the next line starts a new statement; it is not a scope.
        let result = expression("(a, b)\n{ |x, y| x }");
        assert!(
            !matches!(&result, Ok((_, expr)) if matches!(expr.kind, ExprKind::Call(_))),
            "an argument tuple followed by a brace on the next line must not form a call: {result:?}"
        );
    }

    #[test]
    fn test_semicolon_ends_completed_value_application_chain() {
        let source = "ready match { true => { 1 } false => { 0 } }; print";
        let (remaining, expr) = expression(source).unwrap();
        assert!(matches!(expr.kind, ExprKind::Match(_)));
        assert!(remaining.trim_start().starts_with(';'));
    }

    #[test]
    fn test_qualified_builtin_value_constructors() {
        let (remaining, direct_some) = call_expr("42 Option::Some").unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Call(direct_some) = direct_some.kind else {
            panic!("expected direct Option::Some call");
        };
        assert_eq!(direct_some.args.len(), 1);
        assert!(matches!(
            direct_some.function.kind,
            ExprKind::VariantRef(VariantPath { ref enum_name, ref variant_name })
                if enum_name == "Option" && variant_name == "Some"
        ));

        let (remaining, direct_none) = call_expr("() Option::None").unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Call(direct_none) = direct_none.kind else {
            panic!("expected direct Option::None call");
        };
        assert!(direct_none.args.is_empty());
        assert!(matches!(
            direct_none.function.kind,
            ExprKind::VariantRef(VariantPath { ref enum_name, ref variant_name })
                if enum_name == "Option" && variant_name == "None"
        ));

        let (remaining, piped_ok) = pipe_expr("42 |> Result::Ok").unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Pipe(piped_ok) = piped_ok.kind else {
            panic!("expected piped Result::Ok call");
        };
        assert!(matches!(
            piped_ok.target,
            PipeTarget::Expr(target)
                if matches!(target.kind,
                    ExprKind::VariantRef(VariantPath { ref enum_name, ref variant_name })
                        if enum_name == "Result" && variant_name == "Ok")
        ));

        let (remaining, direct_err) = call_expr(r#""missing" Result::Err"#).unwrap();
        assert!(remaining.trim().is_empty());
        let ExprKind::Call(direct_err) = direct_err.kind else {
            panic!("expected direct Result::Err call");
        };
        assert_eq!(direct_err.args.len(), 1);
        assert!(matches!(
            direct_err.function.kind,
            ExprKind::VariantRef(VariantPath { ref enum_name, ref variant_name })
                if enum_name == "Result" && variant_name == "Err"
        ));

        let source = r#"
            fun main: () -> Option<Int32> = {
                42 Option::Some
            }
        "#;
        let (remaining, program) = parse_program(source).unwrap();
        assert!(remaining.trim().is_empty());
        let TopDecl::Function(main) = &program.declarations[0] else {
            panic!("expected main function");
        };
        assert!(matches!(
            main.body.expr.as_deref().map(|expr| &expr.kind),
            Some(ExprKind::Call(call))
                if matches!(call.function.kind,
                    ExprKind::VariantRef(VariantPath { ref enum_name, ref variant_name })
                        if enum_name == "Option" && variant_name == "Some")
        ));
    }

    #[test]
    fn test_legacy_builtin_value_constructors_are_rejected() {
        for source in ["Some(42)", "None"] {
            let err = expression(source).unwrap_err();
            assert!(matches!(
                err,
                nom::Err::Failure(error) if error.message == Some(STALE_OPTION_VALUE_ERROR)
            ));
        }

        for source in ["Ok(42)", "Err(42)"] {
            let err = expression(source).unwrap_err();
            assert!(matches!(
                err,
                nom::Err::Failure(error) if error.message == Some(STALE_RESULT_VALUE_ERROR)
            ));
        }

        assert_eq!(
            pattern("Some(value)").unwrap().1,
            Pattern::Some(Box::new(Pattern::Ident("value".to_string())))
        );
        assert_eq!(pattern("None").unwrap().1, Pattern::None);
        assert_eq!(
            pattern("Ok(value)").unwrap().1,
            Pattern::Ok(Box::new(Pattern::Ident("value".to_string())))
        );
        assert_eq!(
            pattern("Err(error)").unwrap().1,
            Pattern::Err(Box::new(Pattern::Ident("error".to_string())))
        );
    }

    #[test]
    fn test_traditional_variant_constructor_call_is_rejected() {
        let err = expression(r#"CheckoutError::PaymentDeclined("declined")"#).unwrap_err();
        assert!(matches!(err, nom::Err::Failure(_)));
    }

    #[test]
    fn test_qualified_variant_patterns() {
        assert_eq!(
            pattern("CheckoutError::InvalidSku").unwrap().1,
            Pattern::EnumVariant {
                enum_name: "CheckoutError".to_string(),
                variant_name: "InvalidSku".to_string(),
                payload: None,
            }
        );
        assert_eq!(
            pattern("CheckoutError::PaymentDeclined(message)")
                .unwrap()
                .1,
            Pattern::EnumVariant {
                enum_name: "CheckoutError".to_string(),
                variant_name: "PaymentDeclined".to_string(),
                payload: Some(Box::new(Pattern::Ident("message".to_string()))),
            }
        );
    }

    #[test]
    fn test_fun_decl() {
        let input = "fun add: (a: Int32, b: Int32) -> Int32 = { a }";
        let (_, decl) = fun_decl(input).unwrap();
        assert_eq!(decl.name, "add");
        assert_eq!(decl.params.len(), 2);
        assert_eq!(decl.return_type, Some(Type::Named("Int32".to_string())));
    }

    #[test]
    fn test_bare_osv_call_stops_at_newline() {
        let source = r#"
            fun main: () = {
                "Hello, Restrict!"
                println
            }
        "#;
        let (remaining, program) = parse_program(source).unwrap();
        assert!(remaining.trim().is_empty());

        let TopDecl::Function(main) = &program.declarations[0] else {
            panic!("expected main function");
        };
        assert_eq!(main.body.statements.len(), 1);
        assert!(matches!(
            &main.body.statements[0],
            Stmt::Expr(expr)
                if matches!(&expr.kind, ExprKind::StringLit(ref value) if value == "Hello, Restrict!")
        ));
        assert!(matches!(
            main.body.expr.as_deref().map(|expr| &expr.kind),
            Some(ExprKind::Ident(ref name)) if name == "println"
        ));

        let same_line = r#"
            fun main: () = {
                "Hello, Restrict!" println
            }
        "#;
        let (remaining, same_line_program) = parse_program(same_line).unwrap();
        assert!(remaining.trim().is_empty());
        let TopDecl::Function(same_line_main) = &same_line_program.declarations[0] else {
            panic!("expected main function");
        };
        let Some(ExprKind::Call(call)) = same_line_main.body.expr.as_deref().map(|expr| &expr.kind)
        else {
            panic!("expected same-line bare OSV form to remain one call");
        };
        assert!(matches!(call.function.kind, ExprKind::Ident(ref name) if name == "println"));
        assert!(
            matches!(call.args[0].kind, ExprKind::StringLit(ref value) if value == "Hello, Restrict!")
        );
        assert!(same_line_main.body.statements.is_empty());
    }

    #[test]
    fn test_semicolon_terminates_a_bare_osv_expression() {
        let source = r#"
            fun main: (value: Int32) -> Int32 = {
                1 increment;
                value decrement
            }
        "#;
        let (remaining, program) = parse_program(source).unwrap();
        assert!(remaining.trim().is_empty());

        let TopDecl::Function(main) = &program.declarations[0] else {
            panic!("expected main function");
        };
        assert_eq!(main.body.statements.len(), 1);
        assert!(matches!(
            &main.body.statements[0],
            Stmt::Expr(expr)
                if matches!(&expr.kind, ExprKind::Call(call)
                    if matches!(call.function.kind, ExprKind::Ident(ref name) if name == "increment"))
        ));
        assert!(matches!(
            main.body.expr.as_deref().map(|expr| &expr.kind),
            Some(ExprKind::Call(call))
                if matches!(call.function.kind, ExprKind::Ident(ref name) if name == "decrement")
        ));
    }

    #[test]
    fn test_non_callable_value_starts_the_next_expression() {
        let source = r#"
            fun main: () = {
                "Hello, " print
                "Restrict" println
            }
        "#;
        let (remaining, program) = parse_program(source).unwrap();
        assert!(remaining.trim().is_empty());

        let TopDecl::Function(main) = &program.declarations[0] else {
            panic!("expected main function");
        };
        assert_eq!(main.body.statements.len(), 1);
        assert!(matches!(
            &main.body.statements[0],
            Stmt::Expr(expr)
                if matches!(&expr.kind, ExprKind::Call(call)
                    if matches!(call.function.kind, ExprKind::Ident(ref name) if name == "print"))
        ));
        assert!(matches!(
            main.body.expr.as_deref().map(|expr| &expr.kind),
            Some(ExprKind::Call(call))
                if matches!(call.function.kind, ExprKind::Ident(ref name) if name == "println")
        ));
    }

    #[test]
    fn test_binding_value_ends_at_newline() {
        let source = r#"
            fun main: () = {
                val result = 41
                increment
            }
        "#;
        let (remaining, program) = parse_program(source).unwrap();
        assert!(remaining.trim().is_empty());

        let TopDecl::Function(main) = &program.declarations[0] else {
            panic!("expected main function");
        };
        let Stmt::Binding(binding) = &main.body.statements[0] else {
            panic!("expected result binding");
        };
        assert!(matches!(&binding.value.kind, ExprKind::IntLit(41)));
        assert!(matches!(
            main.body.expr.as_deref().map(|expr| &expr.kind),
            Some(ExprKind::Ident(ref name)) if name == "increment"
        ));
    }

    #[test]
    fn test_multiline_pipe_continues_across_newlines_while_direct_osv_stops() {
        let source = r#"
            fun main: () -> Int32 = {
                val x = 10
                x
                    |> add_one
                    |> double
            }
        "#;
        let (remaining, program) = parse_program(source).unwrap();
        assert!(remaining.trim().is_empty());
        let TopDecl::Function(main) = &program.declarations[0] else {
            panic!("expected main function");
        };
        assert_eq!(main.body.statements.len(), 1);
        assert!(matches!(
            main.body.expr.as_deref().map(|expr| &expr.kind),
            Some(ExprKind::Pipe(_))
        ));
    }

    #[test]
    fn test_bare_return_ends_at_newline() {
        let source = r#"
            fun main: () = {
                return
                42
            }
        "#;
        let (remaining, program) = parse_program(source).unwrap();
        assert!(remaining.trim().is_empty());
        let TopDecl::Function(main) = &program.declarations[0] else {
            panic!("expected main function");
        };
        assert_eq!(main.body.statements.len(), 1);
        assert!(matches!(
            &main.body.statements[0],
            Stmt::Expr(expr) if matches!(expr.kind, ExprKind::Return(None))
        ));
        assert!(matches!(
            main.body.expr.as_deref().map(|expr| &expr.kind),
            Some(ExprKind::IntLit(42))
        ));
    }

    #[test]
    fn test_scoped_clauses_and_control_blocks_stop_at_newline() {
        let source = r#"
            fun main: () -> Int32 = {
                mut val idx = 0
                (idx < 3) then {
                    idx = idx + 1
                }
                idx = idx + 1
                idx
            }
        "#;
        let (remaining, program) = parse_program(source).unwrap();
        assert!(remaining.trim().is_empty());
        let TopDecl::Function(main) = &program.declarations[0] else {
            panic!("expected main function");
        };
        assert_eq!(main.body.statements.len(), 3);
        assert!(
            matches!(&main.body.statements[1], Stmt::Expr(e) if matches!(e.kind, ExprKind::Then(_)))
        );
        assert!(matches!(&main.body.statements[2], Stmt::Assignment(_)));

        let scoped_nl = r#"
            fun main: () = {
                values map { it + 1 }
                filter { it > 2 }
            }
        "#;
        let (remaining, scoped_prog) = parse_program(scoped_nl).unwrap();
        assert!(remaining.trim().is_empty());
        let TopDecl::Function(scoped_main) = &scoped_prog.declarations[0] else {
            panic!("expected main function");
        };
        assert_eq!(scoped_main.body.statements.len(), 1);
    }

    #[test]
    fn test_next_line_parens_and_unary_minus_do_not_merge_across_newline() {
        let source = r#"
            fun main: (a: Int32) -> Int32 = {
                val ready = is_ready
                (ready) then {
                    val x = 1
                    -a
                } else {
                    0
                }
            }
        "#;
        let (remaining, program) = parse_program(source).unwrap();
        assert!(remaining.trim().is_empty());
        let TopDecl::Function(main) = &program.declarations[0] else {
            panic!("expected main function");
        };
        assert_eq!(main.body.statements.len(), 1);
        let Some(ExprKind::Then(then_expr)) = main.body.expr.as_deref().map(|e| &e.kind) else {
            panic!("expected then expression");
        };
        assert_eq!(then_expr.then_block.statements.len(), 1);
        assert!(matches!(
            then_expr.then_block.expr.as_deref().map(|e| &e.kind),
            Some(ExprKind::Unary(u)) if matches!(u.op, UnaryOp::Neg)
        ));
    }

    #[test]
    fn test_pipe_expr() {
        let input = "42 |> add 10";
        let (_, expr) = pipe_expr(input).unwrap();
        assert!(matches!(&expr.kind, ExprKind::Pipe(_)));
    }

    #[test]
    fn test_mutable_pipe_rejected() {
        assert!(pipe_expr("42 |>> add").is_err());
    }

    #[test]
    fn test_clone_freeze() {
        let input = "base.clone { hp: 500 } freeze";
        let (_, expr) = simple_expr(input).unwrap();
        assert!(matches!(&expr.kind, ExprKind::Freeze(_)));
    }

    #[test]
    fn test_field_access() {
        let input = "obj.field";
        let (_, expr) = simple_expr(input).unwrap();
        assert!(matches!(&expr.kind, ExprKind::FieldAccess(_, _)));
    }

    #[test]
    fn test_temporal_constraint() {
        let input = "~tx within ~db";
        let (_, constraint) = temporal_constraint(input).unwrap();
        assert_eq!(constraint.inner, "tx");
        assert_eq!(constraint.outer, "db");
    }

    #[test]
    fn test_with_lifetime() {
        let input = "with lifetime<~f> { 42 }";
        let (_, expr) = with_expr(input).unwrap();
        if let ExprKind::WithLifetime(ref wl) = expr.kind {
            assert_eq!(wl.lifetime, "f");
            assert!(!wl.anonymous);
            assert!(wl.constraints.is_empty());
        } else {
            panic!("Expected WithLifetime expression");
        }
    }

    /// Shape of `source` where the written get function `getter` stands for the
    /// reserved index callee, which no source program can spell.
    fn explicit_index_shape(source: &str, getter: &str) -> String {
        shape(&parse_complete_expression(source))
            .replace(&format!("\"{getter}\""), &format!("\"{INDEX_GET_CALLEE}\""))
    }

    fn assert_index_shape(index_source: &str, explicit_source: &str) {
        assert_eq!(
            shape(&parse_complete_expression(index_source)),
            explicit_index_shape(explicit_source, "list_get"),
            "`{index_source}` should parse like `{explicit_source}`"
        );
    }

    #[test]
    fn test_index_expands_to_a_call_of_the_index_callee() {
        let expr = parse_complete_expression("xs[0]");
        let ExprKind::Call(call) = &expr.kind else {
            panic!("`xs[0]` must expand to a call");
        };
        assert!(matches!(&call.function.kind, ExprKind::Ident(name) if name == INDEX_GET_CALLEE));
        assert_eq!(call.args.len(), 2);
        assert!(matches!(&call.args[0].kind, ExprKind::Ident(name) if name == "xs"));
        assert!(matches!(call.args[1].kind, ExprKind::IntLit(0)));
        assert_index_shape("xs[0]", "(xs, 0) list_get");
    }

    #[test]
    fn test_index_chains_with_fields_and_other_indexes() {
        assert_index_shape("grid[i][j]", "((grid, i) list_get, j) list_get");
        assert_index_shape("rec.items[0]", "(rec.items, 0) list_get");
        assert_index_shape("xs[i].name", "((xs, i) list_get).name");
        assert_index_shape("xs[i].items[j]", "(((xs, i) list_get).items, j) list_get");
    }

    #[test]
    fn test_index_on_a_list_literal() {
        assert_index_shape("[1, 2, 3][0]", "([1, 2, 3], 0) list_get");
    }

    #[test]
    fn test_index_accepts_any_expression() {
        assert_index_shape("xs[i + 1]", "(xs, i + 1) list_get");
        assert_index_shape("xs[ys[0]]", "(xs, (ys, 0) list_get) list_get");
        assert_index_shape("xs[ i ]", "(xs, i) list_get");
        assert_index_shape("xs[(a, b) add]", "(xs, (a, b) add) list_get");
    }

    #[test]
    fn test_index_is_an_object_of_direct_osv() {
        assert_index_shape("xs[0] f", "((xs, 0) list_get) f");
        assert_index_shape("xs[0] |> f", "((xs, 0) list_get) |> f");
    }

    #[test]
    fn test_index_inside_an_argument_tuple_and_operators() {
        assert_index_shape("(xs[0], 1) add", "(((xs, 0) list_get), 1) add");
        assert_index_shape("xs[0] + xs[1]", "((xs, 0) list_get) + ((xs, 1) list_get)");
    }

    #[test]
    fn test_index_takes_a_fallback() {
        assert_eq!(
            shape(&parse_complete_expression("xs[0] ?? 1")),
            shape(&parse_complete_expression(&fallback_match_text(
                "xs[0]", "1"
            )))
        );
        let expr = parse_complete_expression("m[\"k\"] ?? 0");
        let ExprKind::Match(expansion) = expr.kind else {
            panic!("`??` must expand to a match");
        };
        assert!(matches!(
            &expansion.expr.kind,
            ExprKind::Call(call)
                if matches!(&call.function.kind, ExprKind::Ident(name) if name == INDEX_GET_CALLEE)
        ));
    }

    #[test]
    fn test_index_requires_no_space_before_the_bracket() {
        // `xs [0]` is not an index: the expression ends before the list.
        let (remaining, expr) = expression("xs [0]").unwrap();
        assert!(matches!(&expr.kind, ExprKind::Call(_)) || remaining.trim_start().starts_with('['));
        let contains_index = format!("{expr:?}").contains(INDEX_GET_CALLEE);
        assert!(!contains_index, "`xs [0]` must not parse as an index");
    }

    #[test]
    fn test_index_without_a_closing_bracket_is_a_syntax_error() {
        for source in ["xs[0", "xs[", "xs[]", "xs[0 + ]"] {
            match expression(source) {
                Err(nom::Err::Failure(err)) => {
                    assert_eq!(err.message, Some(INDEX_SYNTAX_ERROR), "`{source}`");
                }
                other => panic!("`{source}` should be a committed index failure, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_index_on_a_parenthesized_expression() {
        assert_index_shape("(xs)[1]", "(xs, 1) list_get");
        assert_index_shape("(1 mk)[1]", "((1 mk), 1) list_get");
        assert_index_shape("([4, 5, 6])[1]", "([4, 5, 6], 1) list_get");
        assert_index_shape("(a + b)[0]", "(a + b, 0) list_get");
    }

    #[test]
    fn test_index_on_a_parenthesized_expression_chains() {
        assert_index_shape("(xs)[1].name", "((xs, 1) list_get).name");
        assert_index_shape("(grid)[0][1]", "((grid, 0) list_get, 1) list_get");
        assert_index_shape("(xs)[1] double", "((xs, 1) list_get) double");
        assert_index_shape("(xs)[1] |> double", "((xs, 1) list_get) |> double");
        assert_eq!(
            shape(&parse_complete_expression("(m)[\"k\"] ?? 0")),
            shape(&parse_complete_expression(&fallback_match_text(
                "(m)[\"k\"]",
                "0"
            )))
        );
    }

    #[test]
    fn test_parenthesized_value_before_a_spaced_bracket_keeps_its_meaning() {
        // With a space, `[1]` is a separate list literal used as a verb, as before.
        let expr = parse_complete_expression("(xs) [1]");
        let ExprKind::Call(call) = &expr.kind else {
            panic!("`(xs) [1]` must stay a direct OSV call");
        };
        assert!(matches!(&call.function.kind, ExprKind::ListLit(_)));
        assert!(!format!("{expr:?}").contains(INDEX_GET_CALLEE));
    }

    #[test]
    fn test_argument_tuple_cannot_be_indexed() {
        for source in ["(a, b)[0]", "(a, b)[0] f"] {
            let Err(nom::Err::Failure(error)) = expression(source) else {
                panic!("`{source}` should be a committed failure");
            };
            assert_eq!(
                error.message,
                Some(ARGUMENT_TUPLE_INDEX_ERROR),
                "`{source}`"
            );
            assert!(error.located);
            // The failure is at the `[`.
            assert_eq!(error.input, &source[6..], "`{source}`");
        }
    }

    // -- labelled return and block labels ------------------------------------

    fn lambda_of(expr: &Expr) -> &LambdaExpr {
        match &expr.kind {
            ExprKind::Lambda(lambda) => lambda,
            ExprKind::Call(call) => match &call.function.kind {
                ExprKind::Lambda(lambda) => lambda,
                _ => match call.args.last().map(|arg| &arg.kind) {
                    Some(ExprKind::Lambda(lambda)) => lambda,
                    other => panic!("no scope in call: {other:?}"),
                },
            },
            ExprKind::Pipe(_) => panic!("a pipe stage is not a scope"),
            other => panic!("not a scope: {other:?}"),
        }
    }

    #[test]
    fn test_labelled_return_parses_with_and_without_a_value() {
        let expr = parse_complete_expression("return@map 1 + 2");
        let ExprKind::LabelledReturn(labelled) = &expr.kind else {
            panic!("expected a labelled return, got {:?}", expr.kind);
        };
        assert_eq!(labelled.label, "map");
        assert!(matches!(
            labelled.value.as_deref().map(|value| &value.kind),
            Some(ExprKind::Binary(_))
        ));

        let (rest, block) = block_expr("{ return@match\n}").unwrap();
        assert!(rest.trim().is_empty());
        let Some(Stmt::Expr(statement)) = block.statements.first().or(None) else {
            // `return@match` may also be the tail expression of the block.
            let tail = block.expr.as_deref().expect("tail expression");
            assert!(matches!(
                &tail.kind,
                ExprKind::LabelledReturn(LabelledReturnExpr { label, value: None }) if label == "match"
            ));
            return;
        };
        assert!(matches!(
            &statement.kind,
            ExprKind::LabelledReturn(LabelledReturnExpr { label, value: None }) if label == "match"
        ));
    }

    #[test]
    fn test_labelled_return_is_a_fallback_right_side() {
        let expr = parse_complete_expression("value ?? return@map 7");
        let ExprKind::Match(match_expr) = &expr.kind else {
            panic!("expected the expansion of `??`, got {:?}", expr.kind);
        };
        assert_eq!(match_expr.origin, MatchOrigin::Fallback);
        let tail = match_expr.arms[1]
            .body
            .expr
            .as_deref()
            .expect("fallback arm value");
        assert!(matches!(
            &tail.kind,
            ExprKind::LabelledReturn(LabelledReturnExpr { label, value: Some(_) }) if label == "map"
        ));
    }

    #[test]
    fn test_a_verb_block_records_the_label_of_its_verb() {
        for (source, verb) in [
            ("xs map { it }", "map"),
            ("xs |> map { it }", "map"),
            ("(xs, 0) fold { |a, x| a }", "fold"),
            ("(xs, 0) |> fold { |a, x| a }", "fold"),
            ("xs map { it } filter { it }", "filter"),
            ("xs.items map { it }", "map"),
            ("xs obj.method { it }", "method"),
        ] {
            let expr = parse_complete_expression(source);
            let lambda = lambda_of(&expr);
            assert_eq!(lambda.verb_label.as_deref(), Some(verb), "`{source}`");
            assert_eq!(lambda.label, None, "`{source}`");
        }
    }

    #[test]
    fn test_a_scope_opened_from_values_has_no_implicit_label() {
        for source in [
            "value { it }",
            "value |> { it }",
            "(a, b) { |x, y| x }",
            "(a, b) |> { |x, y| x }",
            "(a + b) { it }",
        ] {
            let expr = parse_complete_expression(source);
            let lambda = lambda_of(&expr);
            assert_eq!(lambda.verb_label, None, "`{source}`");
            assert!(lambda.block_form);
        }
    }

    #[test]
    fn test_an_explicit_label_is_recorded_on_every_block_form() {
        for (source, label, verb) in [
            ("body sized@{ it }", "sized", None),
            ("body |> sized@{ it }", "sized", None),
            ("(a, b) both@{ |x, y| x }", "both", None),
            ("(a, b) |> both@{ |x, y| x }", "both", None),
            ("(a) one@{ |x| x }", "one", None),
            ("xs map outer@{ it }", "outer", Some("map")),
            ("xs |> map outer@{ it }", "outer", Some("map")),
            ("(xs, 0) fold acc@{ |s, x| s }", "acc", Some("fold")),
            ("xs map a@{ it } filter b@{ it }", "b", Some("filter")),
        ] {
            let expr = parse_complete_expression(source);
            let lambda = lambda_of(&expr);
            assert_eq!(lambda.label.as_deref(), Some(label), "`{source}`");
            assert_eq!(lambda.verb_label.as_deref(), verb, "`{source}`");
            assert!(lambda.block_form);
        }
    }

    #[test]
    fn test_a_labelled_block_is_not_direct_application_of_the_label() {
        // `body sized@{ ... }` opens a scope from `body`; it never applies a
        // function named `sized` to `body`.
        let expr = parse_complete_expression("body sized@{ it }");
        let ExprKind::Call(call) = &expr.kind else {
            panic!("expected the scope application, got {:?}", expr.kind);
        };
        assert!(matches!(&call.function.kind, ExprKind::Lambda(_)));
        assert!(matches!(&call.args[0].kind, ExprKind::Ident(name) if name == "body"));
    }

    #[test]
    fn test_label_errors_are_located_syntax_errors() {
        let space_message = crate::lexer::stray_at_message(true);
        let stray_message = crate::lexer::stray_at_message(false);
        for (source, message, at) in [
            ("return @map 1", space_message, 7),
            ("body sized @{ it }", space_message, 11),
            (
                "body sized@ { it }",
                LabelError::BlockLabelNeedsBrace.message(),
                5,
            ),
            (
                "body sized@it",
                LabelError::BlockLabelNeedsBrace.message(),
                5,
            ),
            (
                "body then@{ it }",
                LabelError::BlockLabelKeyword.message(),
                5,
            ),
            (
                "body match@{ it }",
                LabelError::BlockLabelKeyword.message(),
                5,
            ),
            ("return@then 1", LabelError::ReturnLabelKeyword.message(), 0),
            ("return@ 1", LabelError::ReturnLabelMissing.message(), 0),
            ("return@", LabelError::ReturnLabelMissing.message(), 0),
            ("value @ other", stray_message, 6),
            ("value @other", space_message, 6),
            ("1@2", stray_message, 1),
        ] {
            let Err(nom::Err::Failure(error)) = expression(source) else {
                panic!("expected a located syntax failure for `{source}`");
            };
            assert_eq!(error.message, Some(message), "`{source}`");
            assert!(error.located, "`{source}`");
            assert_eq!(
                source.len() - error.input.len(),
                at,
                "position of `{source}`"
            );
        }
    }

    #[test]
    fn test_return_at_match_is_the_only_keyword_label() {
        let expr = parse_complete_expression("return@match 1");
        assert!(matches!(
            &expr.kind,
            ExprKind::LabelledReturn(LabelledReturnExpr { label, .. }) if label == "match"
        ));
    }

    #[test]
    fn test_a_stray_at_is_rejected_by_the_whole_program_parser() {
        for source in [
            "fun f: () -> Int32 = { @ }",
            "fun f: () -> Int32 = { 1 @ 2 }",
            "fun f: () -> Int32 = { val @x = 1 }",
            "@App\nfun f: () -> Int32 = { 1 }",
        ] {
            let Err(nom::Err::Failure(error)) = parse_program(source) else {
                panic!("expected `{source}` to be a syntax failure");
            };
            assert!(error.message.is_some(), "`{source}`: {error:?}");
        }
    }
}
