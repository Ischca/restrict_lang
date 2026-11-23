use crate::ast::{Literal, Pattern};
use crate::diagnostics::{
    format_lex_error, format_parse_error, format_release_surface_error, format_type_error_at,
    format_unparsed_input,
};
use crate::formatter::format_source;
use crate::module::{resolve_module_file_for_source, resolve_program_imports_for_file};
use crate::release_surface::check_v001_release_surface;
use crate::type_checker::{format_typed_type, TypeError, TypedType};
use crate::{lex, parse_program, TypeChecker};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer, LspService, Server};

#[derive(Debug)]
pub struct RestrictLanguageServer {
    client: Client,
    documents: std::sync::RwLock<HashMap<Url, String>>,
}

#[allow(deprecated)]
fn document_symbol(
    name: String,
    detail: Option<String>,
    kind: SymbolKind,
    range: Range,
    selection_range: Range,
) -> DocumentSymbol {
    DocumentSymbol {
        name,
        detail,
        kind,
        tags: None,
        deprecated: None,
        range,
        selection_range,
        children: None,
    }
}

#[cfg(test)]
fn lsp_type_error_message(error: &TypeError) -> String {
    let message = sanitize_lsp_diagnostic_text(&error.to_string());
    format!("Type error: {message}")
}

fn format_document_edits(text: &str) -> Option<Vec<TextEdit>> {
    let formatted = format_source(text).ok()?;
    if formatted == text {
        return Some(Vec::new());
    }
    let end = full_document_end_position(text);
    Some(vec![TextEdit {
        range: Range::new(Position::new(0, 0), end),
        new_text: formatted,
    }])
}

fn full_document_end_position(text: &str) -> Position {
    let mut line = 0u32;
    let mut last_line_start = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch == '\n' {
            line += 1;
            last_line_start = idx + 1;
        }
    }
    let col = text[last_line_start..].encode_utf16().count() as u32;
    Position::new(line, col)
}

fn diagnostic_for_message(source: &str, message: String) -> Diagnostic {
    Diagnostic::new_simple(diagnostic_range_for_message(source, &message), message)
}

#[cfg(test)]
fn diagnostic_for_type_error(source: &str, error: &TypeError) -> Diagnostic {
    diagnostic_for_type_error_at(source, error, None)
}

/// A type error diagnostic. With the source range of the failing expression
/// the diagnostic covers exactly that range; without one the position is
/// guessed from the message.
fn diagnostic_for_type_error_at(
    source: &str,
    error: &TypeError,
    span: Option<crate::ast::Span>,
) -> Diagnostic {
    let message = sanitize_lsp_diagnostic_text(&format_type_error_at(source, error, span));
    match span.and_then(|span| span.offsets(source)) {
        Some((start, end)) => Diagnostic::new_simple(
            Range::new(
                position_at_byte_offset(source, start),
                position_at_byte_offset(source, end),
            ),
            message,
        ),
        None => diagnostic_for_message(source, message),
    }
}

/// The LSP position (zero-based line, UTF-16 column) of a byte offset.
fn position_at_byte_offset(source: &str, offset: usize) -> Position {
    let offset = offset.min(source.len());
    let before = &source[..offset];
    let line = before.matches('\n').count() as u32;
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let character = source[line_start..offset].encode_utf16().count() as u32;
    Position::new(line, character)
}

fn diagnostic_range_for_message(source: &str, message: &str) -> Range {
    if message.starts_with("Release surface error") {
        if let Some(function_name) = quoted_name_from_message(message, "function '") {
            if let Some(range) = declaration_name_range(source, "fun", function_name) {
                return range;
            }
        }
        if let Some(binding_name) = quoted_name_from_message(message, "binding '") {
            if let Some(range) = declaration_name_range(source, "val", binding_name) {
                return range;
            }
        }
    }

    if let Some(position) = line_column_from_message(message) {
        return single_character_range(source, position);
    }

    if let Some(binding_name) = binding_name_from_message(message) {
        if let Some(range) = binding_name_range(source, binding_name) {
            return range;
        }
    }

    if let Some(function_name) = quoted_name_from_message(message, "function '") {
        if let Some(range) = declaration_name_range(source, "fun", function_name) {
            return range;
        }
    }

    if let Some(record_name) = quoted_name_from_message(message, "record '") {
        if let Some(range) = declaration_name_range(source, "record", record_name) {
            return range;
        }
    }

    for marker in ["form '", "Form '"] {
        if let Some(form_name) = quoted_name_from_message(message, marker) {
            if let Some(range) = declaration_name_range(source, "form", form_name) {
                return range;
            }
        }
    }

    Range::new(Position::new(0, 0), Position::new(0, 1))
}

fn line_column_from_message(message: &str) -> Option<Position> {
    let line_start = message.find("line ")? + "line ".len();
    let line_end = line_start
        + message[line_start..]
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .map(char::len_utf8)
            .sum::<usize>();
    let line = message[line_start..line_end].parse::<u32>().ok()?;

    let column_marker = message[line_end..].find("column ")? + line_end + "column ".len();
    let column_end = column_marker
        + message[column_marker..]
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .map(char::len_utf8)
            .sum::<usize>();
    let column = message[column_marker..column_end].parse::<u32>().ok()?;

    Some(Position::new(
        line.saturating_sub(1),
        column.saturating_sub(1),
    ))
}

fn binding_name_from_message(message: &str) -> Option<&str> {
    quoted_name_from_message(message, "binding '")
}

fn quoted_name_from_message<'a>(message: &'a str, marker: &str) -> Option<&'a str> {
    let start = message.find(marker)? + marker.len();
    let end = message[start..].find('\'')? + start;
    Some(&message[start..end])
}

fn declaration_name_range(source: &str, keyword: &str, name: &str) -> Option<Range> {
    for (line_index, line) in source.lines().enumerate() {
        let Some(keyword_start) = find_keyword(line, keyword) else {
            continue;
        };
        let after_keyword = keyword_start + keyword.len();
        let rest = &line[after_keyword..];
        let leading_space = rest.len() - rest.trim_start().len();
        let name_start = after_keyword + leading_space;
        let after_name = name_start + name.len();

        if line[name_start..].starts_with(name)
            && line[after_name..]
                .chars()
                .next()
                .is_none_or(|ch| !is_identifier_continue(ch))
        {
            return Some(Range::new(
                Position::new(
                    line_index as u32,
                    byte_to_character(line, name_start) as u32,
                ),
                Position::new(
                    line_index as u32,
                    byte_to_character(line, after_name) as u32,
                ),
            ));
        }
    }

    None
}

fn find_keyword(line: &str, keyword: &str) -> Option<usize> {
    line.match_indices(keyword).find_map(|(idx, _)| {
        let before_ok = line[..idx]
            .chars()
            .next_back()
            .is_none_or(|ch| !is_identifier_continue(ch));
        let after_idx = idx + keyword.len();
        let after_ok = line[after_idx..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace);
        (before_ok && after_ok).then_some(idx)
    })
}

fn is_identifier_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn binding_name_range(source: &str, binding_name: &str) -> Option<Range> {
    for (line_index, line) in source.lines().enumerate() {
        let Some((pattern_start, pattern_end)) = binding_pattern_range(line) else {
            continue;
        };
        let pattern = &line[pattern_start..pattern_end];
        let Some(relative_start) = pattern.find(binding_name) else {
            continue;
        };
        let start = pattern_start + relative_start;
        let end = start + binding_name.len();

        return Some(Range::new(
            Position::new(line_index as u32, byte_to_character(line, start) as u32),
            Position::new(line_index as u32, byte_to_character(line, end) as u32),
        ));
    }

    None
}

fn single_character_range(source: &str, position: Position) -> Range {
    let line = source.lines().nth(position.line as usize).unwrap_or("");
    let line_len = line.encode_utf16().count() as u32;
    let start_character = position.character.min(line_len);
    let end_character = start_character.saturating_add(1).min(line_len.max(1));

    Range::new(
        Position::new(position.line, start_character),
        Position::new(position.line, end_character),
    )
}

fn byte_to_character(line: &str, byte_index: usize) -> usize {
    line[..byte_index.min(line.len())].encode_utf16().count()
}

fn utf16_character_to_byte(line: &str, character: usize) -> Option<usize> {
    let mut utf16_offset = 0;
    for (byte_offset, ch) in line.char_indices() {
        if utf16_offset == character {
            return Some(byte_offset);
        }
        let next_offset = utf16_offset + ch.len_utf16();
        if character < next_offset {
            return Some(byte_offset);
        }
        utf16_offset = next_offset;
    }

    (utf16_offset == character).then_some(line.len())
}

fn collect_diagnostics_for_source(uri: &Url, text: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // Lexing
    match lex(text) {
        Ok((remaining, _tokens)) => {
            // Only report unparsed input if it contains non-whitespace characters
            if !remaining.trim().is_empty() {
                diagnostics.push(diagnostic_for_message(
                    text,
                    format!("Lexer: unparsed input remaining: '{}'", remaining.trim()),
                ));
            }
        }
        Err(e) => {
            diagnostics.push(diagnostic_for_message(text, format_lex_error(text, e)));
            return diagnostics;
        }
    }

    let ast = match parse_and_resolve_program_for_lsp(uri, text) {
        Ok(ast) => ast,
        Err(message) => {
            diagnostics.push(diagnostic_for_message(text, message));
            return diagnostics;
        }
    };

    // Type checking
    let mut type_checker = TypeChecker::new();
    if let Err(e) = type_checker.check_program(&ast) {
        diagnostics.push(diagnostic_for_type_error_at(
            text,
            &e,
            type_checker.error_span(),
        ));
        return diagnostics;
    }

    if let Err(e) = check_v001_release_surface(&ast, &type_checker) {
        diagnostics.push(diagnostic_for_message(
            text,
            format_release_surface_error(text, &e),
        ));
    }

    diagnostics
}

fn parse_and_resolve_program_for_lsp(
    uri: &Url,
    text: &str,
) -> std::result::Result<crate::ast::Program, String> {
    let (remaining, ast) = parse_program(text).map_err(|e| format_parse_error(text, e))?;

    if !remaining.trim().is_empty() {
        return Err(format_unparsed_input(text, remaining));
    }

    if ast.imports.is_empty() {
        return Ok(ast);
    }

    let source_path = uri.to_file_path().map_err(|_| {
        "Import resolution error: source-level imports require a file URI".to_string()
    })?;

    resolve_program_imports_for_file(ast, &source_path)
        .map_err(|e| format!("Import resolution error: {}", e))
}

fn sanitize_lsp_diagnostic_text(message: &str) -> String {
    let message = collapse_internal_type_wrappers(message)
        .replace("InferVar", "inference variable")
        .replace("TypeVarId", "inference variable")
        .replace("Projection", "associated type")
        .replace(" as Container.", " associated type Container::")
        .replace("as Container.", "associated type Container::");
    mask_inference_vars(&message)
}

fn collapse_internal_type_wrappers(message: &str) -> String {
    let mut output = String::with_capacity(message.len());
    let mut index = 0;

    while index < message.len() {
        let replacement = [
            ("InferVar(", "an inferred type"),
            ("TypeVarId(", "an inferred type"),
            ("Projection(", "associated type"),
        ]
        .into_iter()
        .find_map(|(prefix, replacement)| {
            if !message[index..].starts_with(prefix) {
                return None;
            }

            let open_index = index + prefix.len() - 1;
            matching_paren_index(message, open_index).map(|close_index| (replacement, close_index))
        });

        if let Some((replacement, close_index)) = replacement {
            output.push_str(replacement);
            index = close_index + 1;
        } else {
            let ch = message[index..]
                .chars()
                .next()
                .expect("index should point to a char boundary");
            output.push(ch);
            index += ch.len_utf8();
        }
    }

    output
}

fn matching_paren_index(message: &str, open_index: usize) -> Option<usize> {
    let mut depth = 0usize;

    for (offset, ch) in message[open_index..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open_index + offset);
                }
            }
            _ => {}
        }
    }

    None
}

fn mask_inference_vars(message: &str) -> String {
    let mut output = String::with_capacity(message.len());
    let mut chars = message.chars().peekable();

    while let Some(ch) = chars.next() {
        let next_is_digit = chars
            .peek()
            .map(|next| next.is_ascii_digit())
            .unwrap_or(false);
        if ch == '?' && next_is_digit {
            while chars
                .peek()
                .map(|next| next.is_ascii_digit())
                .unwrap_or(false)
            {
                chars.next();
            }
            output.push_str("an inferred type");
        } else {
            output.push(ch);
        }
    }

    output
}

fn builtin_completion_items() -> Vec<CompletionItem> {
    vec![
        CompletionItem::new_simple("val".to_string(), "Immutable variable binding".to_string()),
        CompletionItem::new_simple(
            "mut val".to_string(),
            "Mutable variable binding".to_string(),
        ),
        CompletionItem::new_simple("fun".to_string(), "Function definition".to_string()),
        CompletionItem::new_simple("record".to_string(), "Record type definition".to_string()),
        CompletionItem::new_simple("enum".to_string(), "Closed enum definition".to_string()),
        CompletionItem::new_simple("form".to_string(), "Behavioral contract".to_string()),
        CompletionItem::new_simple("takes".to_string(), "Form adoption".to_string()),
        CompletionItem::new_simple("of".to_string(), "Generic form constraint".to_string()),
        CompletionItem::new_simple("then".to_string(), "Conditional expression".to_string()),
        CompletionItem::new_simple("else".to_string(), "Else clause".to_string()),
        CompletionItem::new_simple("while".to_string(), "While loop".to_string()),
        CompletionItem::new_simple("match".to_string(), "Pattern matching".to_string()),
        CompletionItem::new_simple("with".to_string(), "Context binding".to_string()),
        CompletionItem::new_simple("pub".to_string(), "Source-public declaration".to_string()),
        CompletionItem::new_simple("import".to_string(), "Dotted module import".to_string()),
        CompletionItem::new_simple(
            "impl".to_string(),
            "Record implementation block".to_string(),
        ),
        CompletionItem::new_simple("context".to_string(), "Context declaration".to_string()),
        CompletionItem::new_simple("clone".to_string(), "Clone object".to_string()),
        CompletionItem::new_simple("freeze".to_string(), "Freeze object".to_string()),
        CompletionItem::new_simple("true".to_string(), "Boolean true".to_string()),
        CompletionItem::new_simple("false".to_string(), "Boolean false".to_string()),
        CompletionItem::new_simple(
            "Option::Some".to_string(),
            "Qualified OSV Option value constructor".to_string(),
        ),
        CompletionItem::new_simple(
            "Option::None".to_string(),
            "Qualified OSV empty Option constructor".to_string(),
        ),
        CompletionItem::new_simple(
            "Result::Ok".to_string(),
            "Qualified OSV Result success constructor".to_string(),
        ),
        CompletionItem::new_simple(
            "Result::Err".to_string(),
            "Qualified OSV Result error constructor".to_string(),
        ),
        CompletionItem::new_simple(
            "println".to_string(),
            "fun println: <T of Display>(value: T) -> ()".to_string(),
        ),
        CompletionItem::new_simple(
            "print".to_string(),
            "fun print: <T of Display>(value: T) -> ()".to_string(),
        ),
        CompletionItem::new_simple(
            "display".to_string(),
            "fun display: <T of Display>(value: T) -> String".to_string(),
        ),
        CompletionItem::new_simple(
            "print_int".to_string(),
            "fun print_int: (n: Int32) -> ()".to_string(),
        ),
        CompletionItem::new_simple(
            "print_float".to_string(),
            "fun print_float: (value: Float64) -> ()".to_string(),
        ),
        CompletionItem::new_simple(
            "eprint".to_string(),
            "fun eprint: (value: String) -> ()".to_string(),
        ),
        CompletionItem::new_simple(
            "eprintln".to_string(),
            "fun eprintln: (value: String) -> ()".to_string(),
        ),
        CompletionItem::new_simple(
            "abs".to_string(),
            "fun abs: (x: Int32) -> Int32".to_string(),
        ),
        CompletionItem::new_simple(
            "max".to_string(),
            "fun max: (a: Int32, b: Int32) -> Int32".to_string(),
        ),
        CompletionItem::new_simple(
            "min".to_string(),
            "fun min: (a: Int32, b: Int32) -> Int32".to_string(),
        ),
        CompletionItem::new_simple(
            "pow".to_string(),
            "fun pow: (base: Int32, exp: Int32) -> Int32".to_string(),
        ),
        CompletionItem::new_simple(
            "factorial".to_string(),
            "fun factorial: (n: Int32) -> Int32".to_string(),
        ),
        CompletionItem::new_simple(
            "list_head".to_string(),
            "fun list_head: <T>(list: List<T>) -> Option<T>".to_string(),
        ),
        CompletionItem::new_simple(
            "list_length".to_string(),
            "fun list_length: <T>(list: List<T>) -> Int32".to_string(),
        ),
        CompletionItem::new_simple(
            "list_get".to_string(),
            "fun list_get: <T>(list: List<T>, index: Int32) -> T".to_string(),
        ),
        CompletionItem::new_simple(
            "array_get".to_string(),
            "fun array_get: <T>(array: Array<T, N>, index: Int32) -> T".to_string(),
        ),
        CompletionItem::new_simple(
            "array_set".to_string(),
            "fun array_set: <T>(array: Array<T, N>, index: Int32, value: T) -> Array<T, N> (returns a new array; the argument is not changed)".to_string(),
        ),
        CompletionItem::new_simple(
            "list_tail".to_string(),
            "fun list_tail: <T>(list: List<T>) -> Option<List<T>>".to_string(),
        ),
        CompletionItem::new_simple(
            "list_reverse".to_string(),
            "fun list_reverse: <T>(list: List<T>) -> List<T>".to_string(),
        ),
        CompletionItem::new_simple(
            "list_append".to_string(),
            "fun list_append: <T>(list: List<T>, item: T) -> List<T>".to_string(),
        ),
        CompletionItem::new_simple(
            "list_prepend".to_string(),
            "fun list_prepend: <T>(list: List<T>, item: T) -> List<T>".to_string(),
        ),
        CompletionItem::new_simple(
            "list_concat".to_string(),
            "fun list_concat: <T>(a: List<T>, b: List<T>) -> List<T>".to_string(),
        ),
        CompletionItem::new_simple(
            "list_count".to_string(),
            "fun list_count: <T>(list: List<T>) -> Int32".to_string(),
        ),
        CompletionItem::new_simple(
            "list_is_empty".to_string(),
            "fun list_is_empty: <T>(list: List<T>) -> Boolean".to_string(),
        ),
        CompletionItem::new_simple(
            "option_is_some".to_string(),
            "fun option_is_some: <T>(opt: Option<T>) -> Boolean".to_string(),
        ),
        CompletionItem::new_simple(
            "option_is_none".to_string(),
            "fun option_is_none: <T>(opt: Option<T>) -> Boolean".to_string(),
        ),
        CompletionItem::new_simple(
            "option_unwrap_or".to_string(),
            "fun option_unwrap_or: <T>(opt: Option<T>, default: T) -> T".to_string(),
        ),
        CompletionItem::new_simple(
            "not".to_string(),
            "fun not: (b: Boolean) -> Boolean".to_string(),
        ),
        CompletionItem::new_simple(
            "and".to_string(),
            "fun and: (a: Boolean, b: Boolean) -> Boolean".to_string(),
        ),
        CompletionItem::new_simple(
            "or".to_string(),
            "fun or: (a: Boolean, b: Boolean) -> Boolean".to_string(),
        ),
        CompletionItem::new_simple(
            "identity".to_string(),
            "fun identity: <T>(x: T) -> T".to_string(),
        ),
        CompletionItem::new_simple(
            "map".to_string(),
            "fun map: <T, U>(values: List<T>, mapper: T -> U) -> List<U>".to_string(),
        ),
        CompletionItem::new_simple(
            "filter".to_string(),
            "fun filter: <T>(values: List<T>, predicate: T -> Boolean) -> List<T>".to_string(),
        ),
        CompletionItem::new_simple(
            "fold".to_string(),
            "fun fold: <T, U>(values: List<T>, initial: U, reducer: (U, T) -> U) -> U".to_string(),
        ),
        CompletionItem::new_simple(
            "first_some".to_string(),
            "fun first_some: <T, U>(values: List<T>, finder: T -> Option<U>) -> Option<U>"
                .to_string(),
        ),
        CompletionItem::new_simple(
            "assert".to_string(),
            "fun assert: (condition: Boolean, message: String) -> ()".to_string(),
        ),
        CompletionItem::new_simple(
            "panic".to_string(),
            "fun panic: (message: String) -> ()".to_string(),
        ),
    ]
}

fn literal_symbol_label(literal: &Literal) -> String {
    match literal {
        Literal::Int(value) => value.to_string(),
        Literal::Float(value) => value.to_string(),
        Literal::String(value) => format!("\"{value}\""),
        Literal::Char(value) => format!("'{value}'"),
        Literal::Bool(value) => value.to_string(),
        Literal::Unit => "()".to_string(),
    }
}

fn pattern_symbol_label(pattern: &Pattern) -> String {
    match pattern {
        Pattern::Wildcard => "_".to_string(),
        Pattern::Literal(literal) => literal_symbol_label(literal),
        Pattern::Ident(name) => name.clone(),
        Pattern::Record(name, fields) => format!(
            "{} {{ {} }}",
            name,
            fields
                .iter()
                .map(|(field, pattern)| {
                    if matches!(pattern, Pattern::Ident(binding) if binding == field) {
                        field.clone()
                    } else {
                        format!("{}: {}", field, pattern_symbol_label(pattern))
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Pattern::RecordDestruct {
            type_name,
            fields,
            rest,
        } => {
            let mut parts = fields
                .iter()
                .map(|(field, pattern)| {
                    if matches!(pattern, Pattern::Ident(binding) if binding == field) {
                        field.clone()
                    } else {
                        format!("{}: {}", field, pattern_symbol_label(pattern))
                    }
                })
                .collect::<Vec<_>>();

            if let Some(rest) = rest {
                parts.push(format!("...{rest}"));
            }

            format!("{} {{ {} }}", type_name, parts.join(", "))
        }
        Pattern::Some(inner) => format!("Some({})", pattern_symbol_label(inner)),
        Pattern::None => "None".to_string(),
        Pattern::Ok(inner) => format!("Ok({})", pattern_symbol_label(inner)),
        Pattern::Err(inner) => format!("Err({})", pattern_symbol_label(inner)),
        Pattern::EnumVariant {
            enum_name,
            variant_name,
            payload,
        } => match payload {
            Some(payload) => format!(
                "{}::{}({})",
                enum_name,
                variant_name,
                pattern_symbol_label(payload)
            ),
            None => format!("{}::{}", enum_name, variant_name),
        },
        Pattern::EmptyList => "[]".to_string(),
        Pattern::ListCons(head, tail) => {
            format!(
                "[{} | {}]",
                pattern_symbol_label(head),
                pattern_symbol_label(tail)
            )
        }
        Pattern::ListExact(patterns) => format!(
            "[{}]",
            patterns
                .iter()
                .map(|pattern| pattern_symbol_label(pattern))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn enum_variant_hover_info(
    ast: &crate::ast::Program,
    enum_name: &str,
    variant_name: &str,
) -> Option<String> {
    let enum_decl = ast.declarations.iter().find_map(|decl| {
        let enum_decl = enum_decl_from_top_decl(decl)?;
        (enum_decl.name == enum_name).then_some(enum_decl)
    })?;
    let variant = enum_decl
        .variants
        .iter()
        .find(|variant| variant.name == variant_name)?;

    Some(match &variant.payload {
        Some(payload) => format!(
            "**{}::{}({})**\n\nPayload enum variant.",
            enum_decl.name, variant.name, payload
        ),
        None => format!(
            "**{}::{}**\n\nPayload-free enum variant.",
            enum_decl.name, variant.name
        ),
    })
}

fn enum_hover_info(ast: &crate::ast::Program, word: &str) -> Option<String> {
    if let Some(enum_decl) = ast.declarations.iter().find_map(|decl| {
        let enum_decl = enum_decl_from_top_decl(decl)?;
        (enum_decl.name == word).then_some(enum_decl)
    }) {
        return Some(format!(
            "**enum {}**\n\nClosed enum with {} variants.",
            enum_decl.name,
            enum_decl.variants.len()
        ));
    }

    let mut owners = ast.declarations.iter().filter_map(|decl| {
        let enum_decl = enum_decl_from_top_decl(decl)?;
        enum_decl
            .variants
            .iter()
            .any(|variant| variant.name == word)
            .then_some(enum_decl.name.as_str())
    });
    let owner = owners.next()?;
    if owners.next().is_some() {
        // Bare variant names are ambiguous by design. Qualified source such as
        // `State::Ready` is resolved by the cursor-aware path below.
        return None;
    }
    enum_variant_hover_info(ast, owner, word)
}

fn form_decl_from_top_decl(decl: &crate::ast::TopDecl) -> Option<&crate::ast::FormDecl> {
    match decl {
        crate::ast::TopDecl::Form(form) => Some(form),
        crate::ast::TopDecl::Export(export) => match export.item.as_ref() {
            crate::ast::TopDecl::Form(form) => Some(form),
            _ => None,
        },
        _ => None,
    }
}

fn form_hover_info(ast: &crate::ast::Program, word: &str) -> Option<String> {
    let form = ast.declarations.iter().find_map(|decl| {
        let form = form_decl_from_top_decl(decl)?;
        (form.name == word).then_some(form)
    })?;

    Some(format!(
        "**form {}**\n\nCompile-time contract with {} required method{}.",
        form.name,
        form.methods.len(),
        if form.methods.len() == 1 { "" } else { "s" }
    ))
}

fn form_document_symbol(form: &crate::ast::FormDecl, text: &str) -> Option<DocumentSymbol> {
    let selection_range = declaration_name_range(text, "form", &form.name)?;
    let lines = text.lines().collect::<Vec<_>>();
    let start_line = selection_range.start.line as usize;
    let mut end_line = start_line;
    let mut depth = 0_u32;
    let mut opened = false;

    for (line_index, line) in lines.iter().enumerate().skip(start_line) {
        end_line = line_index;
        for ch in line.chars() {
            match ch {
                '{' => {
                    opened = true;
                    depth += 1;
                }
                '}' if opened => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end_line = line_index;
                        break;
                    }
                }
                _ => {}
            }
        }
        if opened && depth == 0 {
            break;
        }
    }

    let children = form
        .methods
        .iter()
        .filter_map(|method| {
            lines[start_line..=end_line]
                .iter()
                .enumerate()
                .find_map(|(relative_line, line)| {
                    let marker = format!("fun {}", method.name);
                    let marker_start = line.find(&marker)?;
                    let name_start = marker_start + "fun ".len();
                    let line_index = start_line + relative_line;
                    Some(document_symbol(
                        method.name.clone(),
                        Some(format!(
                            "Required method with {} parameters -> {}",
                            method.params.len(),
                            method.return_type
                        )),
                        SymbolKind::METHOD,
                        Range::new(
                            Position::new(line_index as u32, 0),
                            Position::new(line_index as u32, line.encode_utf16().count() as u32),
                        ),
                        Range::new(
                            Position::new(
                                line_index as u32,
                                byte_to_character(line, name_start) as u32,
                            ),
                            Position::new(
                                line_index as u32,
                                byte_to_character(line, name_start + method.name.len()) as u32,
                            ),
                        ),
                    ))
                })
        })
        .collect::<Vec<_>>();

    let mut symbol = document_symbol(
        form.name.clone(),
        Some(format!(
            "Form with {} required method{}",
            form.methods.len(),
            if form.methods.len() == 1 { "" } else { "s" }
        )),
        SymbolKind::INTERFACE,
        Range::new(
            Position::new(start_line as u32, 0),
            Position::new(
                end_line as u32,
                lines
                    .get(end_line)
                    .map_or(0, |line| line.encode_utf16().count() as u32),
            ),
        ),
        selection_range,
    );
    symbol.children = (!children.is_empty()).then_some(children);
    Some(symbol)
}

fn qualified_enum_variant_at_word(
    line: &str,
    word_start: usize,
    word_end: usize,
) -> Option<(String, String)> {
    let bytes = line.as_bytes();
    if word_end > bytes.len()
        || word_start < 2
        || bytes[word_start - 2] != b':'
        || bytes[word_start - 1] != b':'
    {
        return None;
    }

    let enum_end = word_start - 2;
    let mut enum_start = enum_end;
    while enum_start > 0
        && (bytes[enum_start - 1].is_ascii_alphanumeric() || bytes[enum_start - 1] == b'_')
    {
        enum_start -= 1;
    }
    if enum_start == enum_end {
        return None;
    }

    Some((
        line[enum_start..enum_end].to_string(),
        line[word_start..word_end].to_string(),
    ))
}

#[derive(Debug)]
struct SourceToken<'a> {
    text: &'a str,
    offset: usize,
}

fn source_tokens(text: &str) -> Vec<SourceToken<'_>> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut offset = 0;

    while offset < bytes.len() {
        if bytes[offset].is_ascii_whitespace() {
            offset += 1;
            continue;
        }
        if bytes[offset..].starts_with(b"//") {
            offset += 2;
            while offset < bytes.len() && bytes[offset] != b'\n' {
                offset += 1;
            }
            continue;
        }
        if bytes[offset..].starts_with(b"/*") {
            offset += 2;
            while offset + 1 < bytes.len() && !bytes[offset..].starts_with(b"*/") {
                offset += 1;
            }
            offset = (offset + 2).min(bytes.len());
            continue;
        }
        if matches!(bytes[offset], b'"' | b'\'') {
            let quote = bytes[offset];
            offset += 1;
            while offset < bytes.len() {
                if bytes[offset] == b'\\' {
                    offset = (offset + 2).min(bytes.len());
                } else if bytes[offset] == quote {
                    offset += 1;
                    break;
                } else {
                    offset += 1;
                }
            }
            continue;
        }

        let start = offset;
        if bytes[offset].is_ascii_alphabetic() || bytes[offset] == b'_' {
            offset += 1;
            while offset < bytes.len()
                && (bytes[offset].is_ascii_alphanumeric() || bytes[offset] == b'_')
            {
                offset += 1;
            }
        } else if bytes[offset].is_ascii() {
            offset += 1;
        } else {
            offset += text[offset..]
                .chars()
                .next()
                .expect("offset should stay on a UTF-8 boundary")
                .len_utf8();
        }
        tokens.push(SourceToken {
            text: &text[start..offset],
            offset: start,
        });
    }

    tokens
}

fn source_range(text: &str, offset: usize, length: usize) -> Range {
    let prefix = &text[..offset];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() as u32;
    let line_start = prefix.rfind('\n').map_or(0, |index| index + 1);
    let character = text[line_start..offset].encode_utf16().count() as u32;
    let end_character = character + text[offset..offset + length].encode_utf16().count() as u32;
    Range::new(
        Position::new(line, character),
        Position::new(line, end_character),
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct IndexedSymbolKey {
    uri: Url,
    qualified_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexedSymbolKind {
    Function,
    Record,
    Enum,
    EnumVariant,
    Form,
    Context,
    Binding,
}

#[derive(Debug, Clone)]
struct IndexedDefinition {
    key: IndexedSymbolKey,
    name: String,
    /// Name selected by an import. Enum variants belong to their enum API.
    import_name: String,
    range: Range,
    kind: IndexedSymbolKind,
    exported: bool,
    detail: String,
    params: Vec<(String, String)>,
    return_type: Option<String>,
}

#[derive(Debug, Clone)]
struct IndexedImport {
    uri: Url,
    items: crate::ast::ImportItems,
}

#[derive(Debug, Clone)]
struct IndexedFile {
    uri: Url,
    text: String,
    program: Option<crate::ast::Program>,
    definitions: Vec<IndexedDefinition>,
    imports: Vec<IndexedImport>,
}

#[derive(Debug, Default)]
struct WorkspaceIndex {
    files: HashMap<Url, IndexedFile>,
}

impl WorkspaceIndex {
    fn build(root_uri: &Url, root_text: &str, open_documents: &HashMap<Url, String>) -> Self {
        Self::build_with_workspace(root_uri, root_text, open_documents, true)
    }

    fn build_import_closure(
        root_uri: &Url,
        root_text: &str,
        open_documents: &HashMap<Url, String>,
    ) -> Self {
        Self::build_with_workspace(root_uri, root_text, open_documents, false)
    }

    fn build_with_workspace(
        root_uri: &Url,
        root_text: &str,
        open_documents: &HashMap<Url, String>,
        include_workspace_sources: bool,
    ) -> Self {
        let Ok(root_path) = root_uri.to_file_path() else {
            return Self::single_file(root_uri, root_text);
        };

        let mut index = Self::default();
        let mut queue =
            VecDeque::from([(root_uri.clone(), root_text.to_string(), root_path.clone())]);
        if include_workspace_sources {
            if let Some(workspace_root) = restrict_workspace_root(&root_path) {
                for path in restrict_source_files(&workspace_root) {
                    let Ok(uri) = Url::from_file_path(&path) else {
                        continue;
                    };
                    if uri == *root_uri {
                        continue;
                    }
                    let text = open_documents
                        .get(&uri)
                        .cloned()
                        .or_else(|| fs::read_to_string(&path).ok());
                    if let Some(text) = text {
                        queue.push_back((uri, text, path));
                    }
                }
            }
        }
        let mut seen = HashSet::new();

        while let Some((uri, text, resolution_source)) = queue.pop_front() {
            if !seen.insert(uri.clone()) {
                continue;
            }

            let program = parse_complete_program(&text);
            let import_decls = program
                .as_ref()
                .map(|program| program.imports.clone())
                .unwrap_or_else(|| partial_imports(&text));
            let definitions = program
                .as_ref()
                .map(|program| indexed_definitions(&uri, &text, program))
                .unwrap_or_else(|| partial_indexed_definitions(&uri, &text));
            let mut imports = Vec::new();

            for import in import_decls {
                let Ok(path) =
                    resolve_module_file_for_source(&import.module_path, &resolution_source)
                else {
                    continue;
                };
                let Ok(import_uri) = Url::from_file_path(path) else {
                    continue;
                };
                let import_text = open_documents.get(&import_uri).cloned().or_else(|| {
                    import_uri
                        .to_file_path()
                        .ok()
                        .and_then(|path| fs::read_to_string(path).ok())
                });
                imports.push(IndexedImport {
                    uri: import_uri.clone(),
                    items: import.items,
                });
                if let Some(import_text) = import_text {
                    queue.push_back((import_uri, import_text, resolution_source.clone()));
                }
            }

            index.files.insert(
                uri.clone(),
                IndexedFile {
                    uri,
                    text,
                    program,
                    definitions,
                    imports,
                },
            );
        }

        index
    }

    fn single_file(uri: &Url, text: &str) -> Self {
        let program = parse_complete_program(text);
        let definitions = program
            .as_ref()
            .map(|program| indexed_definitions(uri, text, program))
            .unwrap_or_else(|| partial_indexed_definitions(uri, text));
        let file = IndexedFile {
            uri: uri.clone(),
            text: text.to_string(),
            program,
            definitions,
            imports: Vec::new(),
        };
        Self {
            files: HashMap::from([(uri.clone(), file)]),
        }
    }

    fn visible_definitions<'a>(&'a self, file: &'a IndexedFile) -> Vec<&'a IndexedDefinition> {
        let mut definitions = file.definitions.iter().collect::<Vec<_>>();
        for import in &file.imports {
            let Some(imported_file) = self.files.get(&import.uri) else {
                continue;
            };
            definitions.extend(imported_file.definitions.iter().filter(|definition| {
                definition.exported
                    && match &import.items {
                        crate::ast::ImportItems::All => true,
                        crate::ast::ImportItems::Named(names) => {
                            names.iter().any(|name| name == &definition.import_name)
                        }
                    }
            }));
        }
        definitions
    }

    fn definition_at(&self, uri: &Url, position: Position) -> Option<&IndexedDefinition> {
        let file = self.files.get(uri)?;
        file.definitions
            .iter()
            .find(|definition| position_in_range(position, definition.range))
    }

    fn resolve_symbol_at(&self, uri: &Url, position: Position) -> Option<&IndexedDefinition> {
        if let Some(definition) = self.definition_at(uri, position) {
            return Some(definition);
        }
        let file = self.files.get(uri)?;
        let line = file.text.lines().nth(position.line as usize)?;
        let (start, end) =
            RestrictLanguageServer::extract_word_at_position(line, position.character as usize)?;
        let word = &line[start..end];
        if scoped_bindings_at_cursor(&file.text, position)
            .iter()
            .any(|(binding, _)| binding == word)
        {
            return None;
        }
        let qualified = qualified_enum_variant_at_word(line, start, end)
            .map(|(owner, variant)| format!("{owner}::{variant}"));

        self.visible_definitions(file)
            .into_iter()
            .find(|definition| {
                qualified
                    .as_ref()
                    .map_or(definition.name == word, |qualified| {
                        definition.key.qualified_name == *qualified
                    })
            })
    }

    fn references_to(&self, key: &IndexedSymbolKey, include_declaration: bool) -> Vec<Location> {
        let Some(target) = self.files.get(&key.uri).and_then(|file| {
            file.definitions
                .iter()
                .find(|definition| &definition.key == key)
        }) else {
            return Vec::new();
        };
        let mut locations = Vec::new();
        for file in self.files.values() {
            let resolves_to_target = self
                .visible_definitions(file)
                .into_iter()
                .find(|definition| {
                    if target.kind == IndexedSymbolKind::EnumVariant {
                        definition.key.qualified_name == target.key.qualified_name
                    } else {
                        definition.name == target.name
                    }
                })
                .is_some_and(|definition| definition.key == *key);
            if !resolves_to_target {
                continue;
            }

            for token in source_tokens(&file.text) {
                if token.text != target.name {
                    continue;
                }
                let range = source_range(&file.text, token.offset, token.text.len());
                if target.kind == IndexedSymbolKind::EnumVariant {
                    let Some(line) = file.text.lines().nth(range.start.line as usize) else {
                        continue;
                    };
                    let start = utf16_character_to_byte(line, range.start.character as usize)
                        .unwrap_or_default();
                    let end = utf16_character_to_byte(line, range.end.character as usize)
                        .unwrap_or_default();
                    if qualified_enum_variant_at_word(line, start, end)
                        .map(|(owner, variant)| format!("{owner}::{variant}"))
                        .as_deref()
                        != Some(target.key.qualified_name.as_str())
                        && !(file.uri == key.uri && range == target.range)
                    {
                        continue;
                    }
                }
                let is_declaration = file
                    .definitions
                    .iter()
                    .any(|definition| definition.key == *key && definition.range == range);
                if !is_declaration
                    && scoped_bindings_at_cursor(&file.text, range.start)
                        .iter()
                        .any(|(binding, _)| binding == token.text)
                {
                    continue;
                }
                if include_declaration || !is_declaration {
                    locations.push(Location::new(file.uri.clone(), range));
                }
            }
        }
        locations.sort_by(|left, right| {
            left.uri.as_str().cmp(right.uri.as_str()).then_with(|| {
                (left.range.start.line, left.range.start.character)
                    .cmp(&(right.range.start.line, right.range.start.character))
            })
        });
        locations.dedup();
        locations
    }
}

fn restrict_workspace_root(source_file: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut directory = source_file.parent()?;
    let mut fallback = directory.to_path_buf();
    loop {
        if directory.join("LANGUAGE_SPECIFICATION.md").is_file()
            || directory.join("warder.toml").is_file()
        {
            return Some(directory.to_path_buf());
        }
        if directory.join("Cargo.toml").is_file() {
            fallback = directory.to_path_buf();
        }
        let Some(parent) = directory.parent() else {
            break;
        };
        directory = parent;
    }
    Some(fallback)
}

fn restrict_source_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    fn visit(directory: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if matches!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some(".git" | "target" | "node_modules")
                ) {
                    continue;
                }
                visit(&path, files);
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("rl") {
                files.push(path);
            }
        }
    }

    let mut files = Vec::new();
    visit(root, &mut files);
    files.sort();
    files
}

fn position_in_range(position: Position, range: Range) -> bool {
    (position.line > range.start.line
        || (position.line == range.start.line && position.character >= range.start.character))
        && (position.line < range.end.line
            || (position.line == range.end.line && position.character <= range.end.character))
}

fn parse_complete_program(text: &str) -> Option<crate::ast::Program> {
    let (remaining, program) = parse_program(text).ok()?;
    remaining.trim().is_empty().then_some(program)
}

fn partial_imports(text: &str) -> Vec<crate::ast::ImportDecl> {
    text.lines()
        .filter_map(|line| {
            let source = line.split("//").next()?.trim();
            let source = source.strip_prefix("import ")?.trim().trim_end_matches(';');
            let (module, items) = if let Some(module) = source.strip_suffix(".*") {
                (module, crate::ast::ImportItems::All)
            } else {
                let open = source.find(".{")?;
                let names = source[open + 2..].strip_suffix('}')?;
                (
                    &source[..open],
                    crate::ast::ImportItems::Named(
                        names
                            .split(',')
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .map(str::to_string)
                            .collect(),
                    ),
                )
            };
            let module_path = module
                .split('.')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>();
            (!module_path.is_empty()).then_some(crate::ast::ImportDecl { module_path, items })
        })
        .collect()
}

fn indexed_definitions(
    uri: &Url,
    text: &str,
    program: &crate::ast::Program,
) -> Vec<IndexedDefinition> {
    let mut definitions = Vec::new();
    for declaration in &program.declarations {
        indexed_top_decl(uri, text, declaration, false, &mut definitions);
    }
    definitions
}

fn partial_indexed_definitions(uri: &Url, text: &str) -> Vec<IndexedDefinition> {
    let tokens = source_tokens(text);
    let mut definitions = Vec::new();
    let mut depth = 0i32;
    let mut index = 0usize;
    while index < tokens.len() {
        match tokens[index].text {
            "{" => {
                depth += 1;
                index += 1;
                continue;
            }
            "}" => {
                depth -= 1;
                index += 1;
                continue;
            }
            _ => {}
        }
        if depth != 0 {
            index += 1;
            continue;
        }

        let exported = tokens[index].text == "pub";
        let keyword_index = index + usize::from(exported);
        let Some(keyword) = tokens.get(keyword_index).map(|token| token.text) else {
            break;
        };
        let Some(name_token) = tokens.get(keyword_index + 1) else {
            break;
        };
        let kind = match keyword {
            "fun" => IndexedSymbolKind::Function,
            "record" => IndexedSymbolKind::Record,
            "enum" => IndexedSymbolKind::Enum,
            "form" => IndexedSymbolKind::Form,
            "context" => IndexedSymbolKind::Context,
            _ => {
                index += 1;
                continue;
            }
        };
        let name = name_token.text.to_string();
        let end = tokens[keyword_index + 1..]
            .iter()
            .position(|token| token.text == "{")
            .map(|relative| keyword_index + 1 + relative)
            .unwrap_or(tokens.len());
        let params = if kind == IndexedSymbolKind::Function {
            parse_function_params_from_tokens(&tokens[keyword_index..end])
                .into_iter()
                .map(|(name, ty)| (name, ty.unwrap_or_else(|| "inferred".to_string())))
                .collect()
        } else {
            Vec::new()
        };
        definitions.push(IndexedDefinition {
            key: IndexedSymbolKey {
                uri: uri.clone(),
                qualified_name: name.clone(),
            },
            name: name.clone(),
            import_name: name.clone(),
            range: source_range(text, name_token.offset, name_token.text.len()),
            kind,
            exported,
            detail: format!("{keyword} {name}"),
            params,
            return_type: None,
        });

        if kind == IndexedSymbolKind::Enum && end < tokens.len() {
            let mut variant_cursor = end + 1;
            let mut enum_depth = 1i32;
            let mut expect_variant = true;
            while variant_cursor < tokens.len() && enum_depth > 0 {
                match tokens[variant_cursor].text {
                    "{" | "(" | "<" => enum_depth += 1,
                    "}" | ")" | ">" => enum_depth -= 1,
                    "," if enum_depth == 1 => expect_variant = true,
                    variant if enum_depth == 1 && expect_variant => {
                        definitions.push(IndexedDefinition {
                            key: IndexedSymbolKey {
                                uri: uri.clone(),
                                qualified_name: format!("{name}::{variant}"),
                            },
                            name: variant.to_string(),
                            import_name: name.clone(),
                            range: source_range(text, tokens[variant_cursor].offset, variant.len()),
                            kind: IndexedSymbolKind::EnumVariant,
                            exported,
                            detail: format!("{name}::{variant}"),
                            params: Vec::new(),
                            return_type: Some(name.clone()),
                        });
                        expect_variant = false;
                    }
                    _ => {}
                }
                variant_cursor += 1;
            }
        }

        index = keyword_index + 2;
    }
    definitions
}

fn indexed_top_decl(
    uri: &Url,
    text: &str,
    declaration: &crate::ast::TopDecl,
    exported: bool,
    definitions: &mut Vec<IndexedDefinition>,
) {
    use crate::ast::TopDecl;
    if let TopDecl::Export(export) = declaration {
        indexed_top_decl(uri, text, &export.item, true, definitions);
        return;
    }

    let mut push = |name: &str,
                    qualified_name: String,
                    import_name: String,
                    keyword: &str,
                    kind: IndexedSymbolKind,
                    detail: String,
                    params: Vec<(String, String)>,
                    return_type: Option<String>| {
        let Some(range) = declaration_name_range(text, keyword, name) else {
            return;
        };
        definitions.push(IndexedDefinition {
            key: IndexedSymbolKey {
                uri: uri.clone(),
                qualified_name,
            },
            name: name.to_string(),
            import_name,
            range,
            kind,
            exported,
            detail,
            params,
            return_type,
        });
    };

    match declaration {
        TopDecl::Function(function) => push(
            &function.name,
            function.name.clone(),
            function.name.clone(),
            "fun",
            IndexedSymbolKind::Function,
            format!("fun {}", function.name),
            function
                .params
                .iter()
                .map(|param| (param.name.clone(), param.ty.to_string()))
                .collect(),
            function.return_type.as_ref().map(ToString::to_string),
        ),
        TopDecl::Record(record) => push(
            &record.name,
            record.name.clone(),
            record.name.clone(),
            "record",
            IndexedSymbolKind::Record,
            format!("record {}", record.name),
            Vec::new(),
            None,
        ),
        TopDecl::Enum(enum_decl) => {
            push(
                &enum_decl.name,
                enum_decl.name.clone(),
                enum_decl.name.clone(),
                "enum",
                IndexedSymbolKind::Enum,
                format!("enum {}", enum_decl.name),
                Vec::new(),
                None,
            );
            for variant in &enum_decl.variants {
                let Some(range) =
                    enum_variant_definition_range(text, &enum_decl.name, &variant.name)
                else {
                    continue;
                };
                definitions.push(IndexedDefinition {
                    key: IndexedSymbolKey {
                        uri: uri.clone(),
                        qualified_name: format!("{}::{}", enum_decl.name, variant.name),
                    },
                    name: variant.name.clone(),
                    import_name: enum_decl.name.clone(),
                    range,
                    kind: IndexedSymbolKind::EnumVariant,
                    exported,
                    detail: variant.payload.as_ref().map_or_else(
                        || format!("{}::{}", enum_decl.name, variant.name),
                        |payload| {
                            format!(
                                "{}::{}({payload}) -> {}",
                                enum_decl.name, variant.name, enum_decl.name
                            )
                        },
                    ),
                    params: variant
                        .payload
                        .as_ref()
                        .map(|payload| vec![("value".to_string(), payload.to_string())])
                        .unwrap_or_default(),
                    return_type: Some(enum_decl.name.clone()),
                });
            }
        }
        TopDecl::Form(form) => push(
            &form.name,
            form.name.clone(),
            form.name.clone(),
            "form",
            IndexedSymbolKind::Form,
            format!("form {}", form.name),
            Vec::new(),
            None,
        ),
        TopDecl::Context(context) => push(
            &context.name,
            context.name.clone(),
            context.name.clone(),
            "context",
            IndexedSymbolKind::Context,
            format!("context {}", context.name),
            Vec::new(),
            None,
        ),
        TopDecl::Binding(binding) => {
            if let Pattern::Ident(name) = &binding.pattern {
                let Some(range) = binding_name_range(text, name) else {
                    return;
                };
                definitions.push(IndexedDefinition {
                    key: IndexedSymbolKey {
                        uri: uri.clone(),
                        qualified_name: name.clone(),
                    },
                    name: name.clone(),
                    import_name: name.clone(),
                    range,
                    kind: IndexedSymbolKind::Binding,
                    exported,
                    detail: "global binding".to_string(),
                    params: Vec::new(),
                    return_type: binding.type_annotation.as_ref().map(ToString::to_string),
                });
            }
        }
        TopDecl::Export(_) | TopDecl::Impl(_) | TopDecl::Takes(_) => {}
    }
}

fn completion_item_for_definition(definition: &IndexedDefinition) -> CompletionItem {
    let kind = match definition.kind {
        IndexedSymbolKind::Function | IndexedSymbolKind::EnumVariant => {
            Some(CompletionItemKind::FUNCTION)
        }
        IndexedSymbolKind::Record => Some(CompletionItemKind::STRUCT),
        IndexedSymbolKind::Enum => Some(CompletionItemKind::ENUM),
        IndexedSymbolKind::Form => Some(CompletionItemKind::INTERFACE),
        IndexedSymbolKind::Context => Some(CompletionItemKind::CLASS),
        IndexedSymbolKind::Binding => Some(CompletionItemKind::VARIABLE),
    };
    let detail = if definition.kind == IndexedSymbolKind::Function {
        let params = definition
            .params
            .iter()
            .map(|(name, ty)| format!("{name}: {ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "fun {}: ({params}) -> {}",
            definition.name,
            definition.return_type.as_deref().unwrap_or("inferred")
        )
    } else {
        definition.detail.clone()
    };
    CompletionItem {
        label: definition.key.qualified_name.clone(),
        kind,
        detail: Some(detail),
        ..CompletionItem::default()
    }
}

fn keyword_completion_labels() -> &'static [&'static str] {
    &[
        "val", "mut val", "fun", "record", "enum", "form", "takes", "of", "then", "else", "while",
        "match", "with", "pub", "import", "impl", "context", "clone", "freeze", "true", "false",
    ]
}

fn cursor_offset(text: &str, position: Position) -> Option<usize> {
    let mut offset = 0usize;
    for (line_index, line) in text.split_inclusive('\n').enumerate() {
        if line_index == position.line as usize {
            let line = line.strip_suffix('\n').unwrap_or(line);
            return utf16_character_to_byte(line, position.character as usize)
                .map(|byte| offset + byte);
        }
        offset += line.len();
    }
    if position.line as usize == text.lines().count() {
        Some(text.len())
    } else {
        None
    }
}

fn identifier_prefix_before_cursor(text: &str, position: Position) -> Option<(String, String)> {
    let offset = cursor_offset(text, position)?;
    let prefix = &text[..offset];
    let word_start = prefix
        .char_indices()
        .rev()
        .find_map(|(index, ch)| (!is_identifier_continue(ch)).then_some(index + ch.len_utf8()))
        .unwrap_or(0);
    let word = prefix[word_start..].to_string();
    let before_word = &prefix[..word_start];
    let owner_end = before_word.strip_suffix("::")?.len();
    let owner_start = before_word[..owner_end]
        .char_indices()
        .rev()
        .find_map(|(index, ch)| (!is_identifier_continue(ch)).then_some(index + ch.len_utf8()))
        .unwrap_or(0);
    let owner = before_word[owner_start..owner_end].to_string();
    (!owner.is_empty()).then_some((owner, word))
}

type ScopedBinding = (String, Option<String>);
type EnclosingFunctionScope = (Vec<ScopedBinding>, usize);

fn enclosing_function_scope(text: &str, position: Position) -> Option<EnclosingFunctionScope> {
    let cursor = cursor_offset(text, position)?;
    let tokens = source_tokens(text);
    let mut candidate = None;

    for (index, token) in tokens.iter().enumerate() {
        if token.offset >= cursor || token.text != "fun" {
            continue;
        }
        let Some(open_index) = tokens[index + 1..]
            .iter()
            .position(|token| token.text == "{")
            .map(|relative| index + 1 + relative)
        else {
            continue;
        };
        if tokens[open_index].offset >= cursor {
            continue;
        }
        let mut depth = 0i32;
        for scope_token in tokens[open_index..]
            .iter()
            .take_while(|scope_token| scope_token.offset < cursor)
        {
            match scope_token.text {
                "{" => depth += 1,
                "}" => depth -= 1,
                _ => {}
            }
        }
        if depth <= 0 {
            continue;
        }

        let params = parse_function_params_from_tokens(&tokens[index..open_index]);
        candidate = Some((params, tokens[open_index].offset));
    }

    candidate
}

fn parse_function_params_from_tokens(tokens: &[SourceToken<'_>]) -> Vec<(String, Option<String>)> {
    let Some(open) = tokens.iter().position(|token| token.text == "(") else {
        return Vec::new();
    };
    let mut params = Vec::new();
    let mut cursor = open + 1;
    let mut depth = 1i32;
    while cursor < tokens.len() && depth > 0 {
        match tokens[cursor].text {
            "(" | "<" => depth += 1,
            ")" | ">" => depth -= 1,
            name if depth == 1 && tokens.get(cursor + 1).map(|token| token.text) == Some(":") => {
                let mut type_parts = Vec::new();
                let mut type_cursor = cursor + 2;
                let mut type_depth = 0i32;
                while type_cursor < tokens.len() {
                    match tokens[type_cursor].text {
                        "<" | "(" => type_depth += 1,
                        ">" | ")" if type_depth > 0 => type_depth -= 1,
                        "," | ")" if type_depth == 0 => break,
                        part => type_parts.push(part),
                    }
                    type_cursor += 1;
                }
                params.push((name.to_string(), Some(type_parts.concat())));
                cursor = type_cursor;
                continue;
            }
            _ => {}
        }
        cursor += 1;
    }
    params
}

fn scoped_bindings_at_cursor(text: &str, position: Position) -> Vec<(String, Option<String>)> {
    let Some((params, body_start)) = enclosing_function_scope(text, position) else {
        return Vec::new();
    };
    let Some(cursor) = cursor_offset(text, position) else {
        return Vec::new();
    };
    let tokens = source_tokens(text);
    let mut scopes = vec![params];
    let mut index = tokens
        .iter()
        .position(|token| token.offset == body_start)
        .unwrap_or(0)
        + 1;

    while index < tokens.len() && tokens[index].offset < cursor {
        match tokens[index].text {
            "{" => scopes.push(Vec::new()),
            "}" if scopes.len() > 1 => {
                scopes.pop();
            }
            "val" => {
                if let Some(name) = tokens.get(index + 1).filter(|token| {
                    token
                        .text
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
                }) {
                    let binding_type = (tokens.get(index + 2).map(|token| token.text) == Some(":"))
                        .then(|| {
                            tokens[index + 3..]
                                .iter()
                                .take_while(|token| token.text != "=")
                                .map(|token| token.text)
                                .collect::<String>()
                        })
                        .or_else(|| infer_binding_type_from_tokens(&tokens, index));
                    if let Some(scope) = scopes.last_mut() {
                        scope.push((name.text.to_string(), binding_type));
                    }
                }
            }
            _ => {}
        }
        index += 1;
    }

    scopes.into_iter().flatten().collect()
}

fn infer_binding_type_from_tokens(tokens: &[SourceToken<'_>], val_index: usize) -> Option<String> {
    let equals = tokens[val_index + 1..]
        .iter()
        .position(|token| token.text == "=")?
        + val_index
        + 1;
    let first = tokens.get(equals + 1)?.text;
    if first.starts_with('"') {
        return Some("String".to_string());
    }
    if first.starts_with('\'') {
        return Some("Char".to_string());
    }
    if matches!(first, "true" | "false") {
        return Some("Boolean".to_string());
    }
    if first.chars().all(|character| character.is_ascii_digit()) {
        return Some("Int32".to_string());
    }
    if first
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_uppercase())
    {
        return Some(first.to_string());
    }
    None
}

fn operator_member_context(
    text: &str,
    position: Position,
    operator: &str,
) -> Option<(String, String)> {
    let offset = cursor_offset(text, position)?;
    let prefix = &text[..offset];
    let partial_start = prefix
        .char_indices()
        .rev()
        .find_map(|(index, character)| {
            (!is_identifier_continue(character)).then_some(index + character.len_utf8())
        })
        .unwrap_or(0);
    let partial = prefix[partial_start..].to_string();
    let before_partial = prefix[..partial_start].trim_end();
    let before_operator = before_partial.strip_suffix(operator)?.trim_end();
    let receiver_start = before_operator
        .char_indices()
        .rev()
        .find_map(|(index, character)| {
            (!is_identifier_continue(character) && !character.is_ascii_digit())
                .then_some(index + character.len_utf8())
        })
        .unwrap_or(0);
    let receiver = before_operator[receiver_start..].to_string();
    (!receiver.is_empty()).then_some((receiver, partial))
}

fn receiver_type_at_cursor(text: &str, position: Position, receiver: &str) -> Option<String> {
    if let Some((_, ty)) = scoped_bindings_at_cursor(text, position)
        .into_iter()
        .find(|(name, _)| name == receiver)
    {
        return ty;
    }
    if receiver.chars().all(|character| character.is_ascii_digit()) {
        return Some("Int32".to_string());
    }
    if receiver.parse::<f64>().is_ok() && receiver.contains('.') {
        return Some("Float64".to_string());
    }
    if matches!(receiver, "true" | "false") {
        return Some("Boolean".to_string());
    }
    None
}

fn type_base_name(ty: &str) -> &str {
    ty.split(['<', '(']).next().unwrap_or(ty).trim()
}

fn type_accepts(parameter: &str, receiver: &str) -> bool {
    let parameter = parameter.replace(' ', "");
    let receiver = receiver.replace(' ', "");
    parameter == receiver
        || (parameter.len() == 1
            && parameter
                .chars()
                .all(|character| character.is_ascii_uppercase()))
        || type_base_name(&parameter) == type_base_name(&receiver)
}

fn record_field_completions(
    index: &WorkspaceIndex,
    file: &IndexedFile,
    receiver_type: &str,
    prefix: &str,
) -> Vec<CompletionItem> {
    let record_name = type_base_name(receiver_type);
    let Some(definition) = index
        .visible_definitions(file)
        .into_iter()
        .find(|definition| {
            definition.kind == IndexedSymbolKind::Record && definition.name == record_name
        })
    else {
        return Vec::new();
    };
    let Some(record_file) = index.files.get(&definition.key.uri) else {
        return Vec::new();
    };
    let Some(program) = &record_file.program else {
        return Vec::new();
    };
    program
        .declarations
        .iter()
        .filter_map(|declaration| {
            let declaration = match declaration {
                crate::ast::TopDecl::Export(export) => export.item.as_ref(),
                other => other,
            };
            match declaration {
                crate::ast::TopDecl::Record(record) if record.name == record_name => Some(record),
                _ => None,
            }
        })
        .flat_map(|record| record.fields.iter())
        .filter(|field| field.name.starts_with(prefix))
        .map(|field| CompletionItem {
            label: field.name.clone(),
            kind: Some(CompletionItemKind::FIELD),
            detail: Some(field.ty.to_string()),
            ..CompletionItem::default()
        })
        .collect()
}

fn method_completions(
    index: &WorkspaceIndex,
    file: &IndexedFile,
    receiver_type: &str,
    prefix: &str,
) -> Vec<CompletionItem> {
    let receiver_name = type_base_name(receiver_type);
    let visible_type_uris = index
        .visible_definitions(file)
        .into_iter()
        .filter(|definition| {
            matches!(
                definition.kind,
                IndexedSymbolKind::Record | IndexedSymbolKind::Enum
            ) && definition.name == receiver_name
        })
        .map(|definition| definition.key.uri.clone())
        .collect::<HashSet<_>>();
    let mut items = Vec::new();
    for uri in visible_type_uris {
        let Some(program) = index.files.get(&uri).and_then(|file| file.program.as_ref()) else {
            continue;
        };
        for declaration in &program.declarations {
            let functions = match declaration {
                crate::ast::TopDecl::Impl(implementation)
                    if implementation.target == receiver_name =>
                {
                    &implementation.functions
                }
                crate::ast::TopDecl::Takes(takes) if takes.target == receiver_name => {
                    &takes.functions
                }
                _ => continue,
            };
            items.extend(
                functions
                    .iter()
                    .filter(|function| function.name.starts_with(prefix))
                    .map(|function| CompletionItem {
                        label: function.name.clone(),
                        kind: Some(CompletionItemKind::METHOD),
                        detail: Some(format!(
                            "{} method: ({}) -> {}",
                            receiver_name,
                            function
                                .params
                                .iter()
                                .map(|parameter| format!("{}: {}", parameter.name, parameter.ty))
                                .collect::<Vec<_>>()
                                .join(", "),
                            function
                                .return_type
                                .as_ref()
                                .map(ToString::to_string)
                                .unwrap_or_else(|| "inferred".to_string())
                        )),
                        ..CompletionItem::default()
                    }),
            );
        }
    }
    items
}

fn contextual_completions(
    index: &WorkspaceIndex,
    uri: &Url,
    text: &str,
    position: Position,
) -> Vec<CompletionItem> {
    let Some(file) = index.files.get(uri) else {
        return builtin_completion_items();
    };
    let visible = index.visible_definitions(file);

    if let Some((owner, prefix)) = identifier_prefix_before_cursor(text, position) {
        return visible
            .into_iter()
            .filter(|definition| {
                definition.kind == IndexedSymbolKind::EnumVariant
                    && definition
                        .key
                        .qualified_name
                        .starts_with(&format!("{owner}::"))
                    && definition.name.starts_with(&prefix)
            })
            .map(completion_item_for_definition)
            .collect();
    }

    if let Some((receiver, prefix)) = operator_member_context(text, position, ".") {
        if let Some(receiver_type) = receiver_type_at_cursor(text, position, &receiver) {
            return record_field_completions(index, file, &receiver_type, &prefix);
        }
    }

    if let Some((receiver, prefix)) = operator_member_context(text, position, "|>") {
        if let Some(receiver_type) = receiver_type_at_cursor(text, position, &receiver) {
            let checker = TypeChecker::new();
            let mut items = builtin_completion_items()
                .into_iter()
                .filter(|item| item.label.starts_with(&prefix))
                .filter(|item| {
                    checker
                        .checked_function_signature(&item.label)
                        .and_then(|signature| signature.params.first().cloned())
                        .is_some_and(|(_, parameter)| {
                            type_accepts(&format_typed_type(&parameter), &receiver_type)
                        })
                })
                .collect::<Vec<_>>();
            items.extend(
                visible
                    .iter()
                    .filter(|definition| definition.name.starts_with(&prefix))
                    .filter(|definition| {
                        matches!(
                            definition.kind,
                            IndexedSymbolKind::Function | IndexedSymbolKind::EnumVariant
                        ) && definition
                            .params
                            .first()
                            .is_some_and(|(_, parameter)| type_accepts(parameter, &receiver_type))
                    })
                    .map(|definition| completion_item_for_definition(definition)),
            );
            items.extend(method_completions(index, file, &receiver_type, &prefix));
            let mut seen = HashSet::new();
            items.retain(|item| seen.insert(item.label.clone()));
            return items;
        }
    }

    let inside_function = enclosing_function_scope(text, position).is_some();
    let mut items = builtin_completion_items()
        .into_iter()
        .filter(|item| {
            let is_keyword = keyword_completion_labels().contains(&item.label.as_str());
            !is_keyword
                || if inside_function {
                    matches!(
                        item.label.as_str(),
                        "val"
                            | "mut val"
                            | "then"
                            | "else"
                            | "while"
                            | "match"
                            | "with"
                            | "clone"
                            | "freeze"
                            | "true"
                            | "false"
                    )
                } else {
                    matches!(
                        item.label.as_str(),
                        "pub"
                            | "import"
                            | "fun"
                            | "record"
                            | "enum"
                            | "form"
                            | "takes"
                            | "impl"
                            | "context"
                            | "val"
                            | "mut val"
                    )
                }
        })
        .collect::<Vec<_>>();

    items.extend(visible.into_iter().map(completion_item_for_definition));
    if inside_function {
        items.extend(
            scoped_bindings_at_cursor(text, position)
                .into_iter()
                .map(|(name, ty)| CompletionItem {
                    label: name,
                    kind: Some(CompletionItemKind::VARIABLE),
                    detail: ty.map(|ty| format!("local: {ty}")),
                    sort_text: Some("0-local".to_string()),
                    ..CompletionItem::default()
                }),
        );
    }

    let mut seen = HashSet::new();
    items.retain(|item| seen.insert(item.label.clone()));
    items
}

fn inlay_hint(position: Position, label: String, kind: InlayHintKind) -> InlayHint {
    InlayHint {
        position,
        label: InlayHintLabel::String(label),
        kind: Some(kind),
        text_edits: None,
        tooltip: None,
        padding_left: Some(true),
        padding_right: Some(false),
        data: None,
    }
}

fn root_type_analysis(uri: &Url, text: &str) -> Option<(crate::ast::Program, TypeChecker, usize)> {
    let raw = parse_complete_program(text)?;
    let root_declaration_count = raw.declarations.len();
    let resolved = parse_and_resolve_program_for_lsp(uri, text).ok()?;
    let root_start = resolved
        .declarations
        .len()
        .checked_sub(root_declaration_count)?;
    let mut checker = TypeChecker::new();
    checker.check_program(&resolved).ok()?;
    Some((resolved, checker, root_start))
}

fn collect_bindings_from_declarations(
    declarations: &[crate::ast::TopDecl],
) -> Vec<&crate::ast::BindDecl> {
    let mut bindings = Vec::new();
    for declaration in declarations {
        collect_bindings_from_declaration(declaration, &mut bindings);
    }
    bindings
}

fn collect_bindings_from_declaration<'a>(
    declaration: &'a crate::ast::TopDecl,
    bindings: &mut Vec<&'a crate::ast::BindDecl>,
) {
    use crate::ast::TopDecl;
    match declaration {
        TopDecl::Function(function) => collect_bindings_from_block(&function.body, bindings),
        TopDecl::Binding(binding) => {
            bindings.push(binding);
            collect_bindings_from_expr(&binding.value, bindings);
        }
        TopDecl::Impl(implementation) => {
            for function in &implementation.functions {
                collect_bindings_from_block(&function.body, bindings);
            }
        }
        TopDecl::Takes(takes) => {
            for function in &takes.functions {
                collect_bindings_from_block(&function.body, bindings);
            }
        }
        TopDecl::Export(export) => collect_bindings_from_declaration(&export.item, bindings),
        TopDecl::Record(_) | TopDecl::Enum(_) | TopDecl::Form(_) | TopDecl::Context(_) => {}
    }
}

fn collect_bindings_from_block<'a>(
    block: &'a crate::ast::BlockExpr,
    bindings: &mut Vec<&'a crate::ast::BindDecl>,
) {
    for statement in &block.statements {
        match statement {
            crate::ast::Stmt::Binding(binding) => {
                bindings.push(binding);
                collect_bindings_from_expr(&binding.value, bindings);
            }
            crate::ast::Stmt::Assignment(assignment) => {
                collect_bindings_from_expr(&assignment.value, bindings)
            }
            crate::ast::Stmt::Expr(expr) => collect_bindings_from_expr(expr, bindings),
        }
    }
    if let Some(expr) = &block.expr {
        collect_bindings_from_expr(expr, bindings);
    }
}

fn collect_bindings_from_fields<'a>(
    fields: &'a [crate::ast::FieldInit],
    bindings: &mut Vec<&'a crate::ast::BindDecl>,
) {
    for field in fields {
        match field {
            crate::ast::FieldInit::Field { value, .. } | crate::ast::FieldInit::Spread(value) => {
                collect_bindings_from_expr(value, bindings)
            }
        }
    }
}

fn collect_bindings_from_expr<'a>(
    expr: &'a crate::ast::Expr,
    bindings: &mut Vec<&'a crate::ast::BindDecl>,
) {
    use crate::ast::{ExprKind, PipeTarget};
    match &expr.kind {
        ExprKind::RecordLit(record) => collect_bindings_from_fields(&record.fields, bindings),
        ExprKind::Clone(clone) => {
            collect_bindings_from_expr(&clone.base, bindings);
            collect_bindings_from_fields(&clone.updates.fields, bindings);
        }
        ExprKind::PrototypeClone(clone) => {
            collect_bindings_from_fields(&clone.updates.fields, bindings)
        }
        ExprKind::Then(then_expr) => {
            collect_bindings_from_expr(&then_expr.condition, bindings);
            collect_bindings_from_block(&then_expr.then_block, bindings);
            for (condition, block) in &then_expr.else_ifs {
                collect_bindings_from_expr(condition, bindings);
                collect_bindings_from_block(block, bindings);
            }
            if let Some(block) = &then_expr.else_block {
                collect_bindings_from_block(block, bindings);
            }
        }
        ExprKind::While(while_expr) => {
            collect_bindings_from_expr(&while_expr.condition, bindings);
            collect_bindings_from_block(&while_expr.body, bindings);
        }
        ExprKind::Match(match_expr) => {
            collect_bindings_from_expr(&match_expr.expr, bindings);
            for arm in &match_expr.arms {
                collect_bindings_from_block(&arm.body, bindings);
            }
        }
        ExprKind::Call(call) => {
            collect_bindings_from_expr(&call.function, bindings);
            for argument in &call.args {
                collect_bindings_from_expr(argument, bindings);
            }
        }
        ExprKind::Binary(binary) => {
            collect_bindings_from_expr(&binary.left, bindings);
            collect_bindings_from_expr(&binary.right, bindings);
        }
        ExprKind::Unary(unary) => collect_bindings_from_expr(&unary.expr, bindings),
        ExprKind::Cast(cast) => collect_bindings_from_expr(&cast.expr, bindings),
        ExprKind::Pipe(pipe) => {
            collect_bindings_from_expr(&pipe.expr, bindings);
            if let PipeTarget::Expr(target) = &pipe.target {
                collect_bindings_from_expr(target, bindings);
            }
        }
        ExprKind::With(with_expr) => {
            collect_bindings_from_fields(&with_expr.bindings, bindings);
            collect_bindings_from_block(&with_expr.body, bindings);
        }
        ExprKind::WithLifetime(with_lifetime) => {
            collect_bindings_from_block(&with_lifetime.body, bindings)
        }
        ExprKind::Block(block) => collect_bindings_from_block(block, bindings),
        ExprKind::FieldAccess(inner, _) => collect_bindings_from_expr(inner, bindings),
        ExprKind::ListLit(items) | ExprKind::ArrayLit(items) => {
            for item in items {
                collect_bindings_from_expr(item, bindings);
            }
        }
        ExprKind::RangeLit(range) => {
            collect_bindings_from_expr(&range.start, bindings);
            collect_bindings_from_expr(&range.end, bindings);
        }
        ExprKind::Freeze(inner)
        | ExprKind::Await(inner)
        | ExprKind::Spawn(inner)
        | ExprKind::Lambda(crate::ast::LambdaExpr { body: inner, .. }) => {
            collect_bindings_from_expr(inner, bindings)
        }
        ExprKind::Return(Some(inner)) => collect_bindings_from_expr(inner, bindings),
        ExprKind::LabelledReturn(labelled) => {
            if let Some(inner) = &labelled.value {
                collect_bindings_from_expr(inner, bindings);
            }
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
        | ExprKind::Ident(_)
        | ExprKind::VariantRef(_) => {}
    }
}

fn collect_lambdas_from_declarations(
    declarations: &[crate::ast::TopDecl],
) -> Vec<&crate::ast::Expr> {
    let mut lambdas = Vec::new();
    for declaration in declarations {
        collect_lambdas_from_declaration(declaration, &mut lambdas);
    }
    lambdas
}

fn collect_lambdas_from_declaration<'a>(
    declaration: &'a crate::ast::TopDecl,
    lambdas: &mut Vec<&'a crate::ast::Expr>,
) {
    use crate::ast::TopDecl;
    match declaration {
        TopDecl::Function(function) => collect_lambdas_from_block(&function.body, lambdas),
        TopDecl::Binding(binding) => collect_lambdas_from_expr(&binding.value, lambdas),
        TopDecl::Impl(implementation) => {
            for function in &implementation.functions {
                collect_lambdas_from_block(&function.body, lambdas);
            }
        }
        TopDecl::Takes(takes) => {
            for function in &takes.functions {
                collect_lambdas_from_block(&function.body, lambdas);
            }
        }
        TopDecl::Export(export) => collect_lambdas_from_declaration(&export.item, lambdas),
        TopDecl::Record(_) | TopDecl::Enum(_) | TopDecl::Form(_) | TopDecl::Context(_) => {}
    }
}

fn collect_lambdas_from_block<'a>(
    block: &'a crate::ast::BlockExpr,
    lambdas: &mut Vec<&'a crate::ast::Expr>,
) {
    for statement in &block.statements {
        match statement {
            crate::ast::Stmt::Binding(binding) => {
                collect_lambdas_from_expr(&binding.value, lambdas)
            }
            crate::ast::Stmt::Assignment(assignment) => {
                collect_lambdas_from_expr(&assignment.value, lambdas)
            }
            crate::ast::Stmt::Expr(expr) => collect_lambdas_from_expr(expr, lambdas),
        }
    }
    if let Some(expr) = &block.expr {
        collect_lambdas_from_expr(expr, lambdas);
    }
}

fn collect_lambdas_from_fields<'a>(
    fields: &'a [crate::ast::FieldInit],
    lambdas: &mut Vec<&'a crate::ast::Expr>,
) {
    for field in fields {
        match field {
            crate::ast::FieldInit::Field { value, .. } | crate::ast::FieldInit::Spread(value) => {
                collect_lambdas_from_expr(value, lambdas)
            }
        }
    }
}

fn collect_lambdas_from_expr<'a>(
    expr: &'a crate::ast::Expr,
    lambdas: &mut Vec<&'a crate::ast::Expr>,
) {
    use crate::ast::{ExprKind, PipeTarget};
    if matches!(&expr.kind, ExprKind::Lambda(lambda) if !lambda.implicit_focus) {
        lambdas.push(expr);
    }
    match &expr.kind {
        ExprKind::RecordLit(record) => collect_lambdas_from_fields(&record.fields, lambdas),
        ExprKind::Clone(clone) => {
            collect_lambdas_from_expr(&clone.base, lambdas);
            collect_lambdas_from_fields(&clone.updates.fields, lambdas);
        }
        ExprKind::PrototypeClone(clone) => {
            collect_lambdas_from_fields(&clone.updates.fields, lambdas)
        }
        ExprKind::Then(then_expr) => {
            collect_lambdas_from_expr(&then_expr.condition, lambdas);
            collect_lambdas_from_block(&then_expr.then_block, lambdas);
            for (condition, block) in &then_expr.else_ifs {
                collect_lambdas_from_expr(condition, lambdas);
                collect_lambdas_from_block(block, lambdas);
            }
            if let Some(block) = &then_expr.else_block {
                collect_lambdas_from_block(block, lambdas);
            }
        }
        ExprKind::While(while_expr) => {
            collect_lambdas_from_expr(&while_expr.condition, lambdas);
            collect_lambdas_from_block(&while_expr.body, lambdas);
        }
        ExprKind::Match(match_expr) => {
            collect_lambdas_from_expr(&match_expr.expr, lambdas);
            for arm in &match_expr.arms {
                collect_lambdas_from_block(&arm.body, lambdas);
            }
        }
        ExprKind::Call(call) => {
            collect_lambdas_from_expr(&call.function, lambdas);
            for argument in &call.args {
                collect_lambdas_from_expr(argument, lambdas);
            }
        }
        ExprKind::Binary(binary) => {
            collect_lambdas_from_expr(&binary.left, lambdas);
            collect_lambdas_from_expr(&binary.right, lambdas);
        }
        ExprKind::Unary(unary) => collect_lambdas_from_expr(&unary.expr, lambdas),
        ExprKind::Cast(cast) => collect_lambdas_from_expr(&cast.expr, lambdas),
        ExprKind::Pipe(pipe) => {
            collect_lambdas_from_expr(&pipe.expr, lambdas);
            if let PipeTarget::Expr(target) = &pipe.target {
                collect_lambdas_from_expr(target, lambdas);
            }
        }
        ExprKind::With(with_expr) => {
            collect_lambdas_from_fields(&with_expr.bindings, lambdas);
            collect_lambdas_from_block(&with_expr.body, lambdas);
        }
        ExprKind::WithLifetime(with_lifetime) => {
            collect_lambdas_from_block(&with_lifetime.body, lambdas)
        }
        ExprKind::Block(block) => collect_lambdas_from_block(block, lambdas),
        ExprKind::FieldAccess(inner, _) => collect_lambdas_from_expr(inner, lambdas),
        ExprKind::ListLit(items) | ExprKind::ArrayLit(items) => {
            for item in items {
                collect_lambdas_from_expr(item, lambdas);
            }
        }
        ExprKind::RangeLit(range) => {
            collect_lambdas_from_expr(&range.start, lambdas);
            collect_lambdas_from_expr(&range.end, lambdas);
        }
        ExprKind::Freeze(inner) | ExprKind::Await(inner) | ExprKind::Spawn(inner) => {
            collect_lambdas_from_expr(inner, lambdas)
        }
        ExprKind::Return(Some(inner)) => collect_lambdas_from_expr(inner, lambdas),
        ExprKind::LabelledReturn(labelled) => {
            if let Some(inner) = &labelled.value {
                collect_lambdas_from_expr(inner, lambdas);
            }
        }
        ExprKind::Lambda(lambda) => collect_lambdas_from_expr(&lambda.body, lambdas),
        ExprKind::IntLit(_)
        | ExprKind::FloatLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::CharLit(_)
        | ExprKind::BoolLit(_)
        | ExprKind::Unit
        | ExprKind::Break
        | ExprKind::Continue
        | ExprKind::Return(None)
        | ExprKind::Ident(_)
        | ExprKind::VariantRef(_) => {}
    }
}

fn explicit_lambda_parameter_positions(text: &str) -> Vec<Vec<(String, Position)>> {
    let tokens = source_tokens(text);
    let mut lambdas = Vec::new();
    let mut cursor = 0usize;
    while cursor < tokens.len() {
        if tokens[cursor].text != "|" || tokens.get(cursor + 1).map(|token| token.text) == Some(">")
        {
            cursor += 1;
            continue;
        }
        let mut params = Vec::new();
        let mut scan = cursor + 1;
        let mut expect_name = true;
        let mut valid = false;
        while scan < tokens.len() {
            match tokens[scan].text {
                "|" => {
                    valid = !params.is_empty();
                    break;
                }
                "," if !expect_name => expect_name = true,
                name if expect_name
                    && name
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_') =>
                {
                    params.push((
                        name.to_string(),
                        source_range(text, tokens[scan].offset, name.len()).end,
                    ));
                    expect_name = false;
                    if tokens.get(scan + 1).map(|token| token.text) == Some(":") {
                        scan += 2;
                        while scan + 1 < tokens.len() && !matches!(tokens[scan + 1].text, "," | "|")
                        {
                            scan += 1;
                        }
                    }
                }
                _ => break,
            }
            scan += 1;
        }
        if valid {
            lambdas.push(params);
            cursor = scan + 1;
        } else {
            cursor += 1;
        }
    }
    lambdas
}

fn lambda_parameter_hints(
    text: &str,
    declarations: &[crate::ast::TopDecl],
    checker: &TypeChecker,
) -> Vec<InlayHint> {
    let lambda_exprs = collect_lambdas_from_declarations(declarations);
    let source_params = explicit_lambda_parameter_positions(text);
    let mut hints = Vec::new();
    for (expr, positions) in lambda_exprs.into_iter().zip(source_params) {
        let crate::ast::ExprKind::Lambda(lambda) = &expr.kind else {
            continue;
        };
        let Some(TypedType::Function { params, .. }) = checker.checked_expr_type(expr) else {
            continue;
        };
        for ((parameter, position), (ast_parameter, ty)) in positions
            .into_iter()
            .zip(lambda.params.iter().zip(params.iter()))
        {
            if parameter == ast_parameter.name && ast_parameter.type_annotation.is_none() {
                hints.push(inlay_hint(
                    position,
                    format!(": {}", format_typed_type(ty)),
                    InlayHintKind::TYPE,
                ));
            }
        }
    }
    hints
}

fn binding_hint_positions(text: &str) -> Vec<(String, Position)> {
    let tokens = source_tokens(text);
    let mut positions = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.text != "val" {
            continue;
        }
        let Some(name) = tokens.get(index + 1) else {
            continue;
        };
        if !name
            .text
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        {
            continue;
        }
        if tokens.get(index + 2).map(|token| token.text) == Some(":") {
            continue;
        }
        let range = source_range(text, name.offset, name.text.len());
        positions.push((name.text.to_string(), range.end));
    }
    positions
}

fn function_return_hints(
    text: &str,
    declarations: &[crate::ast::TopDecl],
    checker: &TypeChecker,
) -> Vec<InlayHint> {
    let mut hints = Vec::new();
    for declaration in declarations {
        let declaration = match declaration {
            crate::ast::TopDecl::Export(export) => export.item.as_ref(),
            other => other,
        };
        let crate::ast::TopDecl::Function(function) = declaration else {
            continue;
        };
        if function.return_type.is_some() {
            continue;
        }
        let Some(return_type) = checker.checked_function_return_type(&function.name) else {
            continue;
        };
        let Some(name_range) = declaration_name_range(text, "fun", &function.name) else {
            continue;
        };
        let Some(line) = text.lines().nth(name_range.start.line as usize) else {
            continue;
        };
        let Some(equals) = line.find('=') else {
            continue;
        };
        hints.push(inlay_hint(
            Position::new(
                name_range.start.line,
                byte_to_character(line, equals) as u32,
            ),
            format!("-> {}", format_typed_type(&return_type)),
            InlayHintKind::TYPE,
        ));
    }
    hints
}

fn call_parameter_hints(text: &str, checker: &TypeChecker) -> Vec<InlayHint> {
    let tokens = source_tokens(text);
    let mut hints = Vec::new();
    let mut stack = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match token.text {
            "(" => stack.push(index),
            ")" => {
                let Some(open) = stack.pop() else {
                    continue;
                };
                let Some(function_token) = tokens.get(index + 1) else {
                    continue;
                };
                if !function_token
                    .text
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
                {
                    continue;
                }
                let Some(signature) = checker.checked_function_signature(function_token.text)
                else {
                    continue;
                };
                let mut argument_starts = Vec::new();
                let mut depth = 0i32;
                let mut expect_argument = true;
                for argument in &tokens[open + 1..index] {
                    match argument.text {
                        "(" | "[" | "{" => depth += 1,
                        ")" | "]" | "}" => depth -= 1,
                        "," if depth == 0 => expect_argument = true,
                        _ if expect_argument && depth == 0 => {
                            argument_starts.push(argument.offset);
                            expect_argument = false;
                        }
                        _ => {}
                    }
                }
                for (offset, (parameter, _)) in
                    argument_starts.into_iter().zip(signature.params.iter())
                {
                    hints.push(inlay_hint(
                        source_range(text, offset, 0).start,
                        format!("{parameter}:"),
                        InlayHintKind::PARAMETER,
                    ));
                }
            }
            _ => {}
        }
    }
    hints
}

fn compute_inlay_hints(uri: &Url, text: &str, requested_range: Range) -> Vec<InlayHint> {
    let Some((program, checker, root_start)) = root_type_analysis(uri, text) else {
        return Vec::new();
    };
    let root_declarations = &program.declarations[root_start..];
    let bindings = collect_bindings_from_declarations(root_declarations);
    let positions = binding_hint_positions(text);
    let mut hints = Vec::new();
    let mut position_cursor = 0usize;

    for binding in bindings {
        if binding.type_annotation.is_some() {
            continue;
        }
        let Pattern::Ident(name) = &binding.pattern else {
            continue;
        };
        let Some(relative) = positions[position_cursor..]
            .iter()
            .position(|(candidate, _)| candidate == name)
        else {
            continue;
        };
        position_cursor += relative + 1;
        let position = positions[position_cursor - 1].1;
        let Some(ty) = checker.checked_expr_type(&binding.value) else {
            continue;
        };
        hints.push(inlay_hint(
            position,
            format!(": {}", format_typed_type(&ty)),
            InlayHintKind::TYPE,
        ));
    }

    hints.extend(function_return_hints(text, root_declarations, &checker));
    hints.extend(lambda_parameter_hints(text, root_declarations, &checker));
    hints.extend(call_parameter_hints(text, &checker));
    hints.retain(|hint| position_in_range(hint.position, requested_range));
    hints.sort_by_key(|hint| (hint.position.line, hint.position.character));
    hints
}

fn enum_variant_definition_range(text: &str, enum_name: &str, variant_name: &str) -> Option<Range> {
    let tokens = source_tokens(text);
    let mut cursor = 0;

    while cursor < tokens.len() {
        if tokens[cursor].text != "enum"
            || tokens.get(cursor + 1).map(|token| token.text) != Some(enum_name)
        {
            cursor += 1;
            continue;
        }

        cursor += 2;
        while cursor < tokens.len() && tokens[cursor].text != "{" {
            cursor += 1;
        }
        if cursor == tokens.len() {
            return None;
        }

        cursor += 1;
        let mut paren_depth = 0_u32;
        while cursor < tokens.len() {
            let token = &tokens[cursor];
            match token.text {
                "(" => paren_depth += 1,
                ")" => paren_depth = paren_depth.saturating_sub(1),
                "}" if paren_depth == 0 => break,
                _ if paren_depth == 0 && token.text == variant_name => {
                    return Some(source_range(text, token.offset, token.text.len()));
                }
                _ => {}
            }
            cursor += 1;
        }
        return None;
    }

    None
}

fn enum_variant_symbol_at_position(
    ast: &crate::ast::Program,
    text: &str,
    line: &str,
    line_index: usize,
    word_start: usize,
    word_end: usize,
) -> Option<(String, String)> {
    if let Some((enum_name, variant_name)) =
        qualified_enum_variant_at_word(line, word_start, word_end)
    {
        return enum_variant_hover_info(ast, &enum_name, &variant_name)
            .is_some()
            .then_some((enum_name, variant_name));
    }

    ast.declarations.iter().find_map(|decl| {
        let enum_decl = enum_decl_from_top_decl(decl)?;
        enum_decl.variants.iter().find_map(|variant| {
            let range = enum_variant_definition_range(text, &enum_decl.name, &variant.name)?;
            let word_character = byte_to_character(line, word_start) as u32;
            (range.start.line as usize == line_index
                && word_character >= range.start.character
                && word_character < range.end.character)
                .then(|| (enum_decl.name.clone(), variant.name.clone()))
        })
    })
}

#[allow(dead_code)]
fn qualified_enum_variant_reference_ranges(
    text: &str,
    enum_name: &str,
    variant_name: &str,
) -> Vec<Range> {
    source_tokens(text)
        .windows(4)
        .filter(|tokens| {
            tokens[0].text == enum_name
                && tokens[1].text == ":"
                && tokens[2].text == ":"
                && tokens[3].text == variant_name
        })
        .map(|tokens| source_range(text, tokens[3].offset, tokens[3].text.len()))
        .collect()
}

fn enum_decl_from_top_decl(decl: &crate::ast::TopDecl) -> Option<&crate::ast::EnumDecl> {
    match decl {
        crate::ast::TopDecl::Enum(enum_decl) => Some(enum_decl),
        crate::ast::TopDecl::Export(export) => match export.item.as_ref() {
            crate::ast::TopDecl::Enum(enum_decl) => Some(enum_decl),
            _ => None,
        },
        _ => None,
    }
}

fn binding_pattern_range(line: &str) -> Option<(usize, usize)> {
    let pattern_start = line
        .find("mut val ")
        .map(|index| index + "mut val ".len())
        .or_else(|| line.find("val ").map(|index| index + "val ".len()))?;

    let mut paren_depth: u32 = 0;
    let mut brace_depth: u32 = 0;
    let mut bracket_depth: u32 = 0;
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;
    let mut pattern_end = line.len();

    for (offset, char) in line[pattern_start..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }

        if in_string {
            if char == '\\' {
                escaped = true;
            } else if char == '"' {
                in_string = false;
            }
            continue;
        }

        if in_char {
            if char == '\\' {
                escaped = true;
            } else if char == '\'' {
                in_char = false;
            }
            continue;
        }

        match char {
            '"' => in_string = true,
            '\'' => in_char = true,
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '=' | ':' if paren_depth == 0 && brace_depth == 0 && bracket_depth == 0 => {
                pattern_end = pattern_start + offset;
                break;
            }
            _ => {}
        }
    }

    while pattern_end > pattern_start {
        let Some((index, char)) = line[..pattern_end].char_indices().next_back() else {
            break;
        };
        if !char.is_whitespace() {
            break;
        }
        pattern_end = index;
    }

    (pattern_start < pattern_end).then_some((pattern_start, pattern_end))
}

const SEMANTIC_TOKEN_KEYWORD: u32 = 15;
const SEMANTIC_TOKEN_STRING: u32 = 18;
const SEMANTIC_TOKEN_NUMBER: u32 = 19;
const SEMANTIC_TOKEN_OPERATOR: u32 = 21;
const SEMANTIC_TOKEN_TYPE: u32 = 1;
const SEMANTIC_TOKEN_ENUM_MEMBER: u32 = 10;

fn restrict_server_capabilities() -> ServerCapabilities {
    let token_types = vec![
        SemanticTokenType::NAMESPACE,
        SemanticTokenType::TYPE,
        SemanticTokenType::CLASS,
        SemanticTokenType::ENUM,
        SemanticTokenType::INTERFACE,
        SemanticTokenType::STRUCT,
        SemanticTokenType::TYPE_PARAMETER,
        SemanticTokenType::PARAMETER,
        SemanticTokenType::VARIABLE,
        SemanticTokenType::PROPERTY,
        SemanticTokenType::ENUM_MEMBER,
        SemanticTokenType::EVENT,
        SemanticTokenType::FUNCTION,
        SemanticTokenType::METHOD,
        SemanticTokenType::MACRO,
        SemanticTokenType::KEYWORD,
        SemanticTokenType::MODIFIER,
        SemanticTokenType::COMMENT,
        SemanticTokenType::STRING,
        SemanticTokenType::NUMBER,
        SemanticTokenType::REGEXP,
        SemanticTokenType::OPERATOR,
    ];
    debug_assert_eq!(
        token_types[SEMANTIC_TOKEN_KEYWORD as usize],
        SemanticTokenType::KEYWORD
    );
    debug_assert_eq!(
        token_types[SEMANTIC_TOKEN_STRING as usize],
        SemanticTokenType::STRING
    );
    debug_assert_eq!(
        token_types[SEMANTIC_TOKEN_NUMBER as usize],
        SemanticTokenType::NUMBER
    );
    debug_assert_eq!(
        token_types[SEMANTIC_TOKEN_OPERATOR as usize],
        SemanticTokenType::OPERATOR
    );

    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        completion_provider: Some(CompletionOptions {
            resolve_provider: Some(false),
            trigger_characters: Some(vec![".".to_string(), ":".to_string(), "|".to_string()]),
            work_done_progress_options: Default::default(),
            all_commit_characters: None,
            completion_item: None,
        }),
        definition_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: None,
        document_symbol_provider: Some(OneOf::Left(true)),
        workspace_symbol_provider: None,
        code_action_provider: None,
        code_lens_provider: Some(CodeLensOptions {
            resolve_provider: Some(false),
        }),
        document_formatting_provider: Some(OneOf::Left(true)),
        document_range_formatting_provider: None,
        document_on_type_formatting_provider: None,
        rename_provider: None,
        document_link_provider: None,
        color_provider: None,
        folding_range_provider: None,
        declaration_provider: None,
        execute_command_provider: Some(ExecuteCommandOptions {
            commands: vec![
                "restrict.lsp.compile".to_string(),
                "restrict.lsp.typeCheck".to_string(),
                "restrict.lsp.showAST".to_string(),
            ],
            work_done_progress_options: Default::default(),
        }),
        workspace: Some(WorkspaceServerCapabilities {
            workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(OneOf::Left(true)),
            }),
            file_operations: None,
        }),
        semantic_tokens_provider: Some(
            SemanticTokensServerCapabilities::SemanticTokensRegistrationOptions(
                SemanticTokensRegistrationOptions {
                    text_document_registration_options: TextDocumentRegistrationOptions {
                        document_selector: Some(vec![
                            DocumentFilter {
                                language: Some("restrict".to_string()),
                                scheme: Some("file".to_string()),
                                pattern: None,
                            },
                            DocumentFilter {
                                language: Some("restrict".to_string()),
                                scheme: Some("untitled".to_string()),
                                pattern: None,
                            },
                        ]),
                    },
                    semantic_tokens_options: SemanticTokensOptions {
                        work_done_progress_options: WorkDoneProgressOptions::default(),
                        legend: SemanticTokensLegend {
                            token_types,
                            token_modifiers: vec![
                                SemanticTokenModifier::DECLARATION,
                                SemanticTokenModifier::DEFINITION,
                                SemanticTokenModifier::READONLY,
                                SemanticTokenModifier::STATIC,
                                SemanticTokenModifier::DEPRECATED,
                                SemanticTokenModifier::ABSTRACT,
                                SemanticTokenModifier::ASYNC,
                                SemanticTokenModifier::MODIFICATION,
                                SemanticTokenModifier::DOCUMENTATION,
                                SemanticTokenModifier::DEFAULT_LIBRARY,
                            ],
                        },
                        range: None,
                        full: Some(SemanticTokensFullOptions::Bool(true)),
                    },
                    static_registration_options: StaticRegistrationOptions::default(),
                },
            ),
        ),
        inlay_hint_provider: Some(OneOf::Left(true)),
        ..ServerCapabilities::default()
    }
}

impl RestrictLanguageServer {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            documents: std::sync::RwLock::new(HashMap::new()),
        }
    }

    fn get_diagnostics(&self, uri: &Url, text: &str) -> Vec<Diagnostic> {
        collect_diagnostics_for_source(uri, text)
    }

    fn parse_and_resolve_program(
        &self,
        uri: &Url,
        text: &str,
    ) -> std::result::Result<crate::ast::Program, String> {
        parse_and_resolve_program_for_lsp(uri, text)
    }

    #[allow(dead_code)]
    fn find_definition_at_position(
        uri: &Url,
        ast: &crate::ast::Program,
        text: &str,
        position: &Position,
    ) -> Option<Location> {
        // Simple implementation: find function definitions
        let lines: Vec<&str> = text.lines().collect();
        let target_line_idx = position.line as usize;

        if target_line_idx >= lines.len() {
            return None;
        }

        let target_line = lines[target_line_idx];

        // Extract word at cursor position
        let (start, end) =
            Self::extract_word_at_position(target_line, position.character as usize)?;
        let word = &target_line[start..end];

        if let Some((enum_name, variant_name)) =
            enum_variant_symbol_at_position(ast, text, target_line, target_line_idx, start, end)
        {
            // Imported definitions do not have a range in the current document.
            // Return no location instead of incorrectly jumping to a use site.
            return enum_variant_definition_range(text, &enum_name, &variant_name)
                .map(|range| Location::new(uri.clone(), range));
        }

        if ast
            .declarations
            .iter()
            .any(|decl| form_decl_from_top_decl(decl).is_some_and(|form| form.name == word))
        {
            // A resolved imported form is present in the AST but has no
            // declaration range in this document. Do not jump to an `of` or
            // `takes` use merely because it appears on a `fun` line.
            return declaration_name_range(text, "form", word)
                .map(|range| Location::new(uri.clone(), range));
        }

        // Search for function and type definitions.
        for (line_idx, line) in lines.iter().enumerate() {
            if (line.contains("fun ")
                || line.contains("record ")
                || line.contains("enum ")
                || line.contains("form "))
                && line.contains(word)
            {
                if let Some(pos) = line.find(word) {
                    return Some(Location::new(
                        uri.clone(),
                        Range::new(
                            Position::new(line_idx as u32, byte_to_character(line, pos) as u32),
                            Position::new(
                                line_idx as u32,
                                byte_to_character(line, pos + word.len()) as u32,
                            ),
                        ),
                    ));
                }
            }
        }

        None
    }

    fn get_hover_info(
        &self,
        ast: &crate::ast::Program,
        text: &str,
        position: &Position,
    ) -> Option<String> {
        let lines: Vec<&str> = text.lines().collect();
        let target_line_idx = position.line as usize;

        if target_line_idx >= lines.len() {
            return None;
        }

        let target_line = lines[target_line_idx];

        // Extract word at cursor position
        if let Some((start, end)) =
            Self::extract_word_at_position(target_line, position.character as usize)
        {
            let word = &target_line[start..end];
            let enum_variant = enum_variant_symbol_at_position(
                ast,
                text,
                target_line,
                target_line_idx,
                start,
                end,
            )
            .and_then(|(enum_name, variant_name)| {
                enum_variant_hover_info(ast, &enum_name, &variant_name)
            });

            // Provide hover information based on word
            match word {
                "fun" => Some(
                    "**fun** - Function definition keyword\n\nDefines a new function.".to_string(),
                ),
                "val" => Some(
                    "**val** - Immutable variable binding\n\nCreates an immutable binding."
                        .to_string(),
                ),
                "mut" => Some(
                    "**mut** - Mutable variable modifier\n\nMakes a variable mutable.".to_string(),
                ),
                "enum" => Some(
                    "**enum** - Closed sum type definition\n\nDefines qualified variants with zero or one payload."
                        .to_string(),
                ),
                "form" => Some(
                    "**form** - Behavioral contract\n\nDeclares required, fully typed methods for compile-time dispatch."
                        .to_string(),
                ),
                "takes" => Some(
                    "**takes** - Form adoption\n\nImplements a form for a concrete, non-generic record."
                        .to_string(),
                ),
                "of" => Some(
                    "**of** - Form constraint\n\nConstrains a generic type parameter to one or more forms."
                        .to_string(),
                ),
                "then" => Some(
                    "**then** - Conditional expression\n\nConditional branch keyword.".to_string(),
                ),
                "else" => Some(
                    "**else** - Alternative branch\n\nAlternative branch in conditional."
                        .to_string(),
                ),
                "while" => Some("**while** - Loop expression\n\nLoop construct.".to_string()),
                "with" => {
                    Some("**with** - Context binding\n\nBinds context variables.".to_string())
                }
                "clone" => {
                    Some("**clone** - Object cloning\n\nCreates a copy of an object.".to_string())
                }
                "freeze" => {
                    Some("**freeze** - Object freezing\n\nMakes an object immutable.".to_string())
                }
                "true" | "false" => {
                    Some(format!("**{}** - Boolean literal\n\nType: Boolean", word))
                }
                _ => {
                    // Check if it's a standard library function
                    match word {
                        "display" => Some("**fun display: &lt;T of Display&gt;(value: T) -&gt; String**\n\nFormats a Display value as a string.".to_string()),
                        "print" => Some("**fun print: &lt;T of Display&gt;(value: T) -&gt; ()**\n\nPrints a Display value.".to_string()),
                        "println" => Some("**fun println: &lt;T of Display&gt;(value: T) -&gt; ()**\n\nPrints a Display value followed by a newline.".to_string()),
                        "abs" => Some("**fun abs: (x: Int32) -> Int32**\n\nReturns the absolute value of an integer.".to_string()),
                        "max" => Some("**fun max: (a: Int32, b: Int32) -> Int32**\n\nReturns the maximum of two integers.".to_string()),
                        "min" => Some("**fun min: (a: Int32, b: Int32) -> Int32**\n\nReturns the minimum of two integers.".to_string()),
                        "list_head" => Some("**fun list_head: <T>(list: List<T>) -> Option<T>**\n\nReturns the first element of a list.".to_string()),
                        "list_tail" => Some("**fun list_tail: <T>(list: List<T>) -> Option<List<T>>**\n\nReturns the tail of a list.".to_string()),
                        "option_unwrap_or" => Some("**fun option_unwrap_or: <T>(opt: Option<T>, default: T) -> T**\n\nUnwraps an Option or returns a default value.".to_string()),
                        _ => enum_variant
                            .or_else(|| enum_hover_info(ast, word))
                            .or_else(|| form_hover_info(ast, word))
                            .or_else(|| Some(format!("Symbol: **{}**", word))),
                    }
                }
            }
        } else {
            None
        }
    }

    fn extract_document_symbols(ast: &crate::ast::Program, text: &str) -> Vec<DocumentSymbol> {
        let mut symbols = Vec::new();
        let lines: Vec<&str> = text.lines().collect();
        let mut next_binding_line = 0;

        // Extract symbols from AST
        for decl in &ast.declarations {
            if let Some(enum_decl) = enum_decl_from_top_decl(decl) {
                for (line_idx, line) in lines.iter().enumerate() {
                    if line.contains(&format!("enum {}", enum_decl.name)) {
                        let start_pos = line.find(&enum_decl.name).unwrap_or(0);
                        symbols.push(document_symbol(
                            enum_decl.name.clone(),
                            Some(format!(
                                "Closed enum with {} variants",
                                enum_decl.variants.len()
                            )),
                            SymbolKind::ENUM,
                            Range::new(
                                Position::new(line_idx as u32, 0),
                                Position::new(line_idx as u32, line.encode_utf16().count() as u32),
                            ),
                            Range::new(
                                Position::new(
                                    line_idx as u32,
                                    byte_to_character(line, start_pos) as u32,
                                ),
                                Position::new(
                                    line_idx as u32,
                                    byte_to_character(line, start_pos + enum_decl.name.len())
                                        as u32,
                                ),
                            ),
                        ));
                        break;
                    }
                }
                continue;
            }

            if let Some(form) = form_decl_from_top_decl(decl) {
                if let Some(symbol) = form_document_symbol(form, text) {
                    symbols.push(symbol);
                }
                continue;
            }

            match decl {
                crate::ast::TopDecl::Function(func) => {
                    // Find the function in the text to get its position
                    for (line_idx, line) in lines.iter().enumerate() {
                        if line.contains(&format!("fun {}", func.name)) {
                            let start_pos = line.find(&func.name).unwrap_or(0);
                            symbols.push(document_symbol(
                                func.name.clone(),
                                Some(format!("Function with {} parameters", func.params.len())),
                                SymbolKind::FUNCTION,
                                Range::new(
                                    Position::new(line_idx as u32, 0),
                                    Position::new(
                                        line_idx as u32,
                                        line.encode_utf16().count() as u32,
                                    ),
                                ),
                                Range::new(
                                    Position::new(
                                        line_idx as u32,
                                        byte_to_character(line, start_pos) as u32,
                                    ),
                                    Position::new(
                                        line_idx as u32,
                                        byte_to_character(line, start_pos + func.name.len()) as u32,
                                    ),
                                ),
                            ));
                            break;
                        }
                    }
                }
                crate::ast::TopDecl::Record(record) => {
                    for (line_idx, line) in lines.iter().enumerate() {
                        if line.contains(&format!("record {}", record.name)) {
                            let start_pos = line.find(&record.name).unwrap_or(0);
                            symbols.push(document_symbol(
                                record.name.clone(),
                                Some(format!("Record with {} fields", record.fields.len())),
                                SymbolKind::STRUCT,
                                Range::new(
                                    Position::new(line_idx as u32, 0),
                                    Position::new(
                                        line_idx as u32,
                                        line.encode_utf16().count() as u32,
                                    ),
                                ),
                                Range::new(
                                    Position::new(
                                        line_idx as u32,
                                        byte_to_character(line, start_pos) as u32,
                                    ),
                                    Position::new(
                                        line_idx as u32,
                                        byte_to_character(line, start_pos + record.name.len())
                                            as u32,
                                    ),
                                ),
                            ));
                            break;
                        }
                    }
                }
                crate::ast::TopDecl::Binding(binding) => {
                    let binding_name = pattern_symbol_label(&binding.pattern);
                    for (line_idx, line) in lines.iter().enumerate().skip(next_binding_line) {
                        if let Some((start_pos, end_pos)) = binding_pattern_range(line) {
                            next_binding_line = line_idx + 1;
                            symbols.push(document_symbol(
                                binding_name.clone(),
                                Some(if binding.mutable {
                                    "Mutable variable".to_string()
                                } else {
                                    "Immutable variable".to_string()
                                }),
                                SymbolKind::VARIABLE,
                                Range::new(
                                    Position::new(line_idx as u32, 0),
                                    Position::new(
                                        line_idx as u32,
                                        line.encode_utf16().count() as u32,
                                    ),
                                ),
                                Range::new(
                                    Position::new(
                                        line_idx as u32,
                                        byte_to_character(line, start_pos) as u32,
                                    ),
                                    Position::new(
                                        line_idx as u32,
                                        byte_to_character(line, end_pos) as u32,
                                    ),
                                ),
                            ));
                            break;
                        }
                    }
                }
                _ => {} // Handle other declaration types
            }
        }

        symbols
    }

    fn extract_word_at_position(line: &str, character: usize) -> Option<(usize, usize)> {
        let byte_idx = utf16_character_to_byte(line, character)?;
        let mut start = byte_idx;
        let mut end = byte_idx;

        while let Some(ch) = line[..start].chars().next_back() {
            if !is_identifier_continue(ch) {
                break;
            }
            start -= ch.len_utf8();
        }

        while let Some(ch) = line[end..].chars().next() {
            if !is_identifier_continue(ch) {
                break;
            }
            end += ch.len_utf8();
        }

        if start == end {
            return None;
        }

        Some((start, end))
    }

    #[allow(dead_code)]
    fn find_references_at_position(
        uri: &Url,
        ast: &crate::ast::Program,
        text: &str,
        position: &Position,
        include_declaration: bool,
    ) -> Vec<Location> {
        let mut references = Vec::new();
        let lines: Vec<&str> = text.lines().collect();
        let target_line_idx = position.line as usize;

        if target_line_idx >= lines.len() {
            return references;
        }

        let target_line = lines[target_line_idx];

        // Extract word at cursor position
        if let Some((start, end)) =
            Self::extract_word_at_position(target_line, position.character as usize)
        {
            let word = &target_line[start..end];

            if let Some((enum_name, variant_name)) =
                enum_variant_symbol_at_position(ast, text, target_line, target_line_idx, start, end)
            {
                references.extend(
                    qualified_enum_variant_reference_ranges(text, &enum_name, &variant_name)
                        .into_iter()
                        .map(|range| Location::new(uri.clone(), range)),
                );
                if include_declaration {
                    if let Some(range) =
                        enum_variant_definition_range(text, &enum_name, &variant_name)
                    {
                        references.push(Location::new(uri.clone(), range));
                    }
                }
                references.sort_by_key(|location| {
                    (location.range.start.line, location.range.start.character)
                });
                references.dedup_by(|left, right| left.range == right.range);
                return references;
            }

            // Search for all occurrences of this word
            for (line_idx, line) in lines.iter().enumerate() {
                let mut search_start = 0;
                while let Some(pos) = line[search_start..].find(word) {
                    let actual_pos = search_start + pos;

                    // Check if this is a whole word match
                    let is_word_boundary = (actual_pos == 0
                        || line[..actual_pos]
                            .chars()
                            .next_back()
                            .is_none_or(|ch| !is_identifier_continue(ch)))
                        && (actual_pos + word.len() >= line.len()
                            || line[actual_pos + word.len()..]
                                .chars()
                                .next()
                                .is_none_or(|ch| !is_identifier_continue(ch)));

                    if is_word_boundary {
                        // Skip the original position if not including declaration
                        if !include_declaration
                            && line_idx == target_line_idx
                            && actual_pos == start
                        {
                            search_start = actual_pos + word.len();
                            continue;
                        }

                        references.push(Location::new(
                            uri.clone(),
                            Range::new(
                                Position::new(
                                    line_idx as u32,
                                    byte_to_character(line, actual_pos) as u32,
                                ),
                                Position::new(
                                    line_idx as u32,
                                    byte_to_character(line, actual_pos + word.len()) as u32,
                                ),
                            ),
                        ));
                    }

                    search_start = actual_pos + word.len();
                }
            }
        }

        references
    }

    fn generate_semantic_tokens(_ast: &crate::ast::Program, text: &str) -> Vec<SemanticToken> {
        let mut tokens = Vec::new();
        let lines: Vec<&str> = text.lines().collect();
        let mut previous_position: Option<(usize, usize)> = None;
        let mut in_block_comment = false;

        for (line_idx, line) in lines.iter().enumerate() {
            let mut byte_idx = 0;

            while byte_idx < line.len() {
                let remaining = &line[byte_idx..];
                if in_block_comment {
                    if let Some(end) = remaining.find("*/") {
                        byte_idx += end + 2;
                        in_block_comment = false;
                        continue;
                    }
                    break;
                }
                if remaining.starts_with("//") {
                    break;
                }
                if remaining.starts_with("/*") {
                    byte_idx += 2;
                    in_block_comment = true;
                    continue;
                }

                let current = remaining.chars().next().expect("non-empty remainder");
                if current.is_whitespace() {
                    byte_idx += current.len_utf8();
                    continue;
                }

                if let Some((token_byte_length, token_type)) =
                    Self::classify_token_at_position(line, byte_idx)
                {
                    let token_start = line[..byte_idx].encode_utf16().count();
                    let token_length = line[byte_idx..byte_idx + token_byte_length]
                        .encode_utf16()
                        .count();
                    let (delta_line, delta_start) = match previous_position {
                        Some((previous_line, previous_start)) if previous_line == line_idx => {
                            (0, token_start.saturating_sub(previous_start) as u32)
                        }
                        Some((previous_line, _)) => {
                            ((line_idx - previous_line) as u32, token_start as u32)
                        }
                        None => (line_idx as u32, token_start as u32),
                    };

                    tokens.push(SemanticToken {
                        delta_line,
                        delta_start,
                        length: token_length as u32,
                        token_type,
                        token_modifiers_bitset: 0,
                    });
                    previous_position = Some((line_idx, token_start));
                    byte_idx += token_byte_length;
                } else {
                    byte_idx += current.len_utf8();
                }
            }
        }

        tokens
    }

    fn classify_token_at_position(line: &str, byte_idx: usize) -> Option<(usize, u32)> {
        let remaining = line.get(byte_idx..)?;
        let has_identifier_prefix = byte_idx > 0
            && line[..byte_idx]
                .chars()
                .next_back()
                .is_some_and(is_identifier_continue);

        // Keywords
        let keywords = [
            ("fun", SEMANTIC_TOKEN_KEYWORD),
            ("val", SEMANTIC_TOKEN_KEYWORD),
            ("mut", SEMANTIC_TOKEN_KEYWORD),
            ("then", SEMANTIC_TOKEN_KEYWORD),
            ("else", SEMANTIC_TOKEN_KEYWORD),
            ("while", SEMANTIC_TOKEN_KEYWORD),
            ("match", SEMANTIC_TOKEN_KEYWORD),
            ("with", SEMANTIC_TOKEN_KEYWORD),
            ("clone", SEMANTIC_TOKEN_KEYWORD),
            ("freeze", SEMANTIC_TOKEN_KEYWORD),
            ("record", SEMANTIC_TOKEN_KEYWORD),
            ("enum", SEMANTIC_TOKEN_KEYWORD),
            ("form", SEMANTIC_TOKEN_KEYWORD),
            ("takes", SEMANTIC_TOKEN_KEYWORD),
            ("of", SEMANTIC_TOKEN_KEYWORD),
            ("pub", SEMANTIC_TOKEN_KEYWORD),
            ("import", SEMANTIC_TOKEN_KEYWORD),
            ("export", SEMANTIC_TOKEN_KEYWORD),
            ("impl", SEMANTIC_TOKEN_KEYWORD),
            ("context", SEMANTIC_TOKEN_KEYWORD),
            ("temporal", SEMANTIC_TOKEN_KEYWORD),
            ("within", SEMANTIC_TOKEN_KEYWORD),
            ("where", SEMANTIC_TOKEN_KEYWORD),
            ("as", SEMANTIC_TOKEN_KEYWORD),
            ("fatal", SEMANTIC_TOKEN_KEYWORD),
            ("lifetime", SEMANTIC_TOKEN_KEYWORD),
            ("await", SEMANTIC_TOKEN_KEYWORD),
            ("spawn", SEMANTIC_TOKEN_KEYWORD),
            ("true", SEMANTIC_TOKEN_KEYWORD),
            ("false", SEMANTIC_TOKEN_KEYWORD),
        ];

        if !has_identifier_prefix {
            for (keyword, token_type) in keywords {
                if let Some(suffix) = remaining.strip_prefix(keyword) {
                    if suffix
                        .chars()
                        .next()
                        .is_none_or(|ch| !is_identifier_continue(ch))
                    {
                        return Some((keyword.len(), token_type));
                    }
                }
            }

            for name in [
                "Int32", "Int64", "Float64", "String", "Char", "Boolean", "List", "Array",
                "Option", "Result", "Range", "Self",
            ] {
                if let Some(suffix) = remaining.strip_prefix(name) {
                    if suffix
                        .chars()
                        .next()
                        .is_none_or(|ch| !is_identifier_continue(ch))
                    {
                        return Some((name.len(), SEMANTIC_TOKEN_TYPE));
                    }
                }
            }

            for variant in ["Some", "None", "Ok", "Err"] {
                let Some(suffix) = remaining.strip_prefix(variant) else {
                    continue;
                };
                // Check word boundary
                if suffix
                    .chars()
                    .next()
                    .is_none_or(|ch| !is_identifier_continue(ch))
                {
                    return Some((variant.len(), SEMANTIC_TOKEN_ENUM_MEMBER));
                }
            }
        }

        // Numbers
        if !has_identifier_prefix && remaining.starts_with("0x") {
            let length = remaining[2..]
                .chars()
                .take_while(|ch| ch.is_ascii_hexdigit() || *ch == '_')
                .map(char::len_utf8)
                .sum::<usize>();
            if length > 0 {
                return Some((length + 2, SEMANTIC_TOKEN_NUMBER));
            }
        } else if !has_identifier_prefix
            && remaining
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_digit())
        {
            let length = numeric_token_length(remaining);
            return Some((length, SEMANTIC_TOKEN_NUMBER));
        }

        // Strings and characters
        if remaining.starts_with('"') || remaining.starts_with('\'') {
            let delimiter = remaining.chars().next().expect("checked delimiter");
            let mut length = delimiter.len_utf8();
            let mut escaped = false;
            for ch in remaining[delimiter.len_utf8()..].chars() {
                length += ch.len_utf8();
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == delimiter {
                    break;
                }
            }
            return Some((length, SEMANTIC_TOKEN_STRING));
        }

        for operator in [
            "...", "|>", "??", "=>", "->", "==", "!=", "<=", ">=", "&&", "||", "::", "..", "+",
            "-", "*", "/", "%", "<", ">", "!", "~", "=", ".",
        ] {
            if remaining.starts_with(operator) {
                return Some((operator.len(), SEMANTIC_TOKEN_OPERATOR));
            }
        }

        None
    }
}

fn numeric_token_length(remaining: &str) -> usize {
    let bytes = remaining.as_bytes();
    let mut index = 0;

    while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'_') {
        index += 1;
    }
    if index < bytes.len()
        && bytes[index] == b'.'
        && bytes.get(index + 1).is_some_and(u8::is_ascii_digit)
    {
        index += 1;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'_') {
            index += 1;
        }
    }
    if index < bytes.len() && matches!(bytes[index], b'e' | b'E') {
        let exponent_start = index;
        index += 1;
        if index < bytes.len() && matches!(bytes[index], b'+' | b'-') {
            index += 1;
        }
        let digits_start = index;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'_') {
            index += 1;
        }
        if index == digits_start {
            index = exponent_start;
        }
    }

    index
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[test]
    fn type_error_diagnostic_hides_inference_variable_ids() {
        let message = lsp_type_error_message(&TypeError::CannotInferType("?0".to_string()));

        assert!(message.contains("Cannot infer type"));
        assert!(!message.contains("?0"));
        assert!(!message.contains("InferVar"));
    }

    #[test]
    fn type_error_diagnostic_hides_nested_inference_placeholder_detail() {
        let message =
            lsp_type_error_message(&TypeError::CannotInferType("Option<?12>".to_string()));

        assert!(message.contains("Cannot infer type"));
        assert!(message.contains("type annotation") || message.contains("concrete type"));
        assert!(!message.contains("?12"));
        assert!(!message.contains("an inferred type"));
        assert!(!message.contains("unknown type"));
    }

    #[test]
    fn type_error_diagnostic_preserves_actionable_inference_detail() {
        let none_message = lsp_type_error_message(&TypeError::CannotInferType(
            "Option::None requires an expected Option type".to_string(),
        ));
        let empty_list_message = lsp_type_error_message(&TypeError::CannotInferType(
            "empty list requires an expected List type".to_string(),
        ));
        let lambda_message = lsp_type_error_message(&TypeError::CannotInferType(
            "lambda parameter types require annotations or an expected function type".to_string(),
        ));

        assert!(none_message.contains("Option::None requires an expected Option type"));
        assert!(empty_list_message.contains("empty list requires an expected List type"));
        assert!(lambda_message
            .contains("lambda parameter types require annotations or an expected function type"));
        assert!(!none_message.contains("?0"));
        assert!(!empty_list_message.contains("InferVar"));
        assert!(!lambda_message.contains("Projection"));
    }

    #[test]
    fn type_error_diagnostic_preserves_binding_context_for_unresolved_collection() {
        let message = lsp_type_error_message(&TypeError::CannotInferType(
            "binding 'items' has unresolved type List<?0>".to_string(),
        ));

        assert!(message.contains("binding 'items'"));
        assert!(message.contains("empty list requires an expected List type"));
        assert!(!message.contains("?0"));
        assert!(!message.contains("an inferred type"));
        assert!(!message.contains("InferVar"));
    }

    #[test]
    fn type_error_diagnostic_points_to_unresolved_binding() {
        let source = "fun main: () -> Int32 = {\n    val items = [];\n    0\n}\n";
        let diagnostic = diagnostic_for_type_error(
            source,
            &TypeError::CannotInferType("binding 'items' has unresolved type List<?0>".to_string()),
        );

        assert!(diagnostic.message.contains("binding 'items'"));
        assert_eq!(diagnostic.range.start, Position::new(1, 8));
        assert_eq!(diagnostic.range.end, Position::new(1, 13));
    }

    #[test]
    fn non_callable_osv_verb_diagnostic_points_to_statement_continuation() {
        let source = "fun main: () -> Int32 = {\n    val first = 1;\n    val second = 2;\n    first\n    second\n}\n";
        let diagnostic = diagnostic_for_type_error(
            source,
            &TypeError::NonCallableVerb {
                name: "second".to_string(),
                found: "Int32".to_string(),
            },
        );

        assert!(diagnostic.message.contains("insert `;` before it"));
        assert_eq!(diagnostic.range.start, Position::new(4, 4));
        assert_eq!(diagnostic.range.end, Position::new(4, 5));
    }

    #[test]
    fn published_diagnostics_preserve_inference_context_and_binding_range() {
        let source = "fun main: () -> Int32 = {\n    val items = [];\n    0\n}\n";
        let uri = Url::parse("file:///tmp/unresolved-list.rl").expect("valid file uri");
        let diagnostics = collect_diagnostics_for_source(&uri, source);

        assert_eq!(diagnostics.len(), 1);
        let diagnostic = &diagnostics[0];
        assert!(diagnostic
            .message
            .contains("Cannot infer type for binding 'items'"));
        assert!(
            diagnostic
                .message
                .contains("empty list requires an expected List type"),
            "diagnostic should preserve the actionable empty-list context: {}",
            diagnostic.message
        );
        assert!(!diagnostic.message.contains("?0"));
        assert_eq!(diagnostic.range.start, Position::new(1, 8));
        assert_eq!(diagnostic.range.end, Position::new(1, 13));
    }

    #[test]
    fn published_diagnostics_include_release_surface_errors() {
        let source = r#"
pub fun release_label: () = {
    "stable"
}

fun main: () -> Int32 = {
    1
}
"#;
        let uri = Url::parse("file:///tmp/release-surface.rl").expect("valid file uri");
        let diagnostics = collect_diagnostics_for_source(&uri, source);

        assert_eq!(diagnostics.len(), 1);
        let diagnostic = &diagnostics[0];
        assert!(
            diagnostic
                .message
                .contains("Release surface error: Exported function 'release_label'"),
            "diagnostic should identify the release surface gate: {}",
            diagnostic.message
        );
        assert!(
            diagnostic
                .message
                .contains("return type String requires a composite host ABI"),
            "diagnostic should explain the unsupported export ABI: {}",
            diagnostic.message
        );
        assert!(
            !diagnostic.message.contains("Type error"),
            "release surface failures should not be mislabeled as type errors: {}",
            diagnostic.message
        );
        assert_eq!(diagnostic.range.start, Position::new(1, 8));
        assert_eq!(diagnostic.range.end, Position::new(1, 21));
    }

    #[tokio::test]
    async fn compile_command_rejects_exported_generic_before_codegen() {
        let source = r#"
pub fun public_identity: <T>(value: T) -> T = {
    value
}

fun main: () -> Int32 = {
    1
}
"#;
        let uri =
            Url::parse("file:///tmp/restrict-lsp-exported-generic.rl").expect("valid file uri");
        let result = execute_lsp_test_command("restrict.lsp.compile", uri, source).await;

        assert_eq!(
            result.get("success").and_then(serde_json::Value::as_bool),
            Some(false)
        );
        let message = result
            .get("message")
            .and_then(serde_json::Value::as_str)
            .expect("command response should include a message");

        assert!(
            message.contains("Release surface error: Exported generic function 'public_identity'"),
            "compile command should report release validation wording: {message}"
        );
        assert!(
            message.contains("requires a concrete ABI"),
            "compile command should explain the unsupported generic ABI: {message}"
        );
        assert!(
            !message.contains("Code generation error"),
            "compile command should fail before codegen: {message}"
        );
        assert!(
            result.get("output").is_none(),
            "release validation failures should not report codegen output: {result}"
        );
    }

    #[tokio::test]
    async fn compile_command_uses_checked_forward_float64_signature() {
        let source = r#"
fun adjusted: (value: Float64) = {
    value |> risk
}

fun risk: (value: Float64) = {
    value + 0.5
}

fun main: () -> Float64 = {
    41.5 |> adjusted
}
"#;
        let source_path = std::env::temp_dir().join(format!(
            "restrict-lsp-checked-forward-{}.rl",
            std::process::id()
        ));
        let wat_path = source_path.with_extension("wat");
        let uri = Url::from_file_path(&source_path).expect("temporary path should become a URI");
        let result = execute_lsp_test_command("restrict.lsp.compile", uri, source).await;

        assert_eq!(
            result.get("success").and_then(serde_json::Value::as_bool),
            Some(true),
            "LSP compile should succeed: {result}"
        );
        let wat = std::fs::read_to_string(&wat_path).expect("LSP should write checked WAT");
        assert!(wat.contains("(func $adjusted (param $value f64) (result f64)"));
        wat::parse_str(&wat).expect("LSP WAT should assemble");

        let _ = std::fs::remove_file(wat_path);
    }

    #[tokio::test]
    async fn type_check_command_reports_release_validation_failure() {
        let source = r#"
pub fun release_label: () = {
    "stable"
}

fun main: () -> Int32 = {
    1
}
"#;
        let uri =
            Url::parse("file:///tmp/restrict-lsp-composite-export.rl").expect("valid file uri");
        let result = execute_lsp_test_command("restrict.lsp.typeCheck", uri, source).await;

        assert_eq!(
            result.get("success").and_then(serde_json::Value::as_bool),
            Some(false)
        );
        assert_eq!(
            result
                .get("diagnostics")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );
        let message = result
            .get("message")
            .and_then(serde_json::Value::as_str)
            .expect("command response should include a message");

        assert!(
            message.contains("release validation failed"),
            "typeCheck command should mention release validation: {message}"
        );
    }

    #[test]
    fn parser_diagnostic_uses_reported_line_and_column_range() {
        let source = "fun main: () -> Int32 = {\n    val answer =\n}\n";
        let diagnostic = diagnostic_for_message(
            source,
            "Parsing error at line 2, column 5: unexpected input near `val answer =`".to_string(),
        );

        assert!(diagnostic.message.contains("Parsing error at line"));
        assert_ne!(
            diagnostic.range,
            Range::new(Position::new(0, 0), Position::new(0, 1))
        );
        assert_eq!(diagnostic.range.start.line, 1);
    }

    #[test]
    fn syntax_error_diagnostics_point_at_the_failing_token_not_an_earlier_valid_one() {
        let uri = Url::parse("file:///tmp/diagnostic_position.rl").unwrap();

        // The valid `ys[0]` on line 4 comes before the broken index on line 5.
        let index = "export fun run: () -> Int32 = {\n    mut val ys = [1, 2]\n    mut val xs = [3, 4]\n    val a = ys[0]\n    val b = xs[0 1]\n    a\n}\n";
        let diagnostics = collect_diagnostics_for_source(&uri, index);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].range.start.line, 4, "{:?}", diagnostics[0]);
        assert_eq!(
            diagnostics[0].range.start.character, 14,
            "{:?}",
            diagnostics[0]
        );

        // The valid `??` on line 6 comes before the broken one on line 7.
        let fallback = "fun mk: (n: Int32) -> Option<Int32> = {\n    (n > 0) then { n Option::Some } else { Option::None }\n}\n\nexport fun run: () -> Int32 = {\n    val a = (0 mk) ?? 5\n    val b = (0 mk) ?? |> abs\n    a\n}\n";
        let diagnostics = collect_diagnostics_for_source(&uri, fallback);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].range.start.line, 6, "{:?}", diagnostics[0]);
        assert_eq!(
            diagnostics[0].range.start.character, 19,
            "{:?}",
            diagnostics[0]
        );
    }

    #[test]
    fn type_error_diagnostics_cover_the_failing_expression() {
        let uri = Url::parse("file:///tmp/type_error_range.rl").unwrap();

        // Two functions with the same shape of mistake: the range must be the
        // expression in the second one, and cover exactly that expression.
        let source = "fun first: () -> Int32 = {\n    val x: Int32 = 1\n    x\n}\n\nfun second: () -> Int32 = {\n    val x: Int32 = \"a\"\n    x\n}\n";
        let diagnostics = collect_diagnostics_for_source(&uri, source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].range,
            Range::new(Position::new(6, 19), Position::new(6, 22)),
            "{:?}",
            diagnostics[0]
        );
        assert!(
            diagnostics[0].message.contains("at line 7, column 20"),
            "{}",
            diagnostics[0].message
        );

        // A binary expression spanning several characters, after a wide
        // character so the columns are UTF-16 units, not bytes.
        let source =
            "fun f: (n: Int32) -> Int32 = {\n    val label = \"\u{3042}\"\n    n + \"s\"\n}\n";
        let diagnostics = collect_diagnostics_for_source(&uri, source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].range,
            Range::new(Position::new(2, 4), Position::new(2, 11)),
            "{:?}",
            diagnostics[0]
        );

        // Errors outside any expression keep the earlier name-based position.
        let source = "fun f: () -> Nope = {\n    1\n}\n";
        let diagnostics = collect_diagnostics_for_source(&uri, source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    }

    #[test]
    fn type_error_diagnostic_hides_projection_details() {
        let message = lsp_type_error_message(&TypeError::UnresolvedProjection(
            "?0 as Container.Mapped<String>".to_string(),
        ));

        assert!(message.contains("Cannot resolve generic collection result type"));
        assert!(!message.contains("?0"));
        assert!(!message.contains("Projection"));
        assert!(!message.contains("Container.Mapped"));
    }

    #[test]
    fn fallback_diagnostic_sanitizer_masks_internal_terms() {
        let message = sanitize_lsp_diagnostic_text(
            "expected InferVar(TypeVarId(?12)), found Projection(?13 as Container.Item)",
        );

        assert_eq!(message, "expected an inferred type, found associated type");
    }

    #[test]
    fn builtin_completion_signatures_use_current_restrict_types() {
        let items = builtin_completion_items();
        let details = items
            .iter()
            .filter_map(|item| item.detail.as_deref())
            .collect::<Vec<_>>();
        let joined_details = details.join("\n");

        assert!(joined_details.contains("fun print_int: (n: Int32) -> ()"));
        assert!(joined_details.contains("fun list_is_empty: <T>(list: List<T>) -> Boolean"));
        assert!(joined_details.contains("fun assert: (condition: Boolean, message: String) -> ()"));
        assert!(items.iter().any(|item| item.label == "enum"));
        assert!(items.iter().any(|item| item.label == "form"));
        assert!(items.iter().any(|item| item.label == "takes"));
        assert!(items.iter().any(|item| item.label == "of"));
        assert!(items.iter().any(|item| item.label == "Option::Some"));
        assert!(items.iter().any(|item| item.label == "Option::None"));
        assert!(items.iter().any(|item| item.label == "Result::Ok"));
        assert!(items.iter().any(|item| item.label == "Result::Err"));
        assert!(!items.iter().any(|item| item.label == "Some"));
        assert!(!items.iter().any(|item| item.label == "None"));

        for item in &items {
            assert_ne!(item.label, "let");
            assert_ne!(item.label, "fn");
        }

        for detail in details {
            assert_no_legacy_public_syntax(detail);
            assert_no_function_first_signature(detail);
        }
    }

    #[test]
    fn pattern_symbol_labels_use_current_restrict_syntax() {
        let record = Pattern::Record(
            "Point".to_string(),
            vec![
                ("x".to_string(), Pattern::Ident("x".to_string())),
                ("y".to_string(), Pattern::Ident("y".to_string())),
            ],
        );
        let spread = Pattern::RecordDestruct {
            type_name: "User".to_string(),
            fields: vec![
                (
                    "role".to_string(),
                    Pattern::Literal(Literal::String("admin".to_string())),
                ),
                ("name".to_string(), Pattern::Ident("name".to_string())),
            ],
            rest: Some("profile".to_string()),
        };
        let list_cons = Pattern::ListCons(
            Box::new(Pattern::Ident("head".to_string())),
            Box::new(Pattern::Ident("tail".to_string())),
        );
        let enum_variant = Pattern::EnumVariant {
            enum_name: "ParseError".to_string(),
            variant_name: "Message".to_string(),
            payload: Some(Box::new(Pattern::Ident("message".to_string()))),
        };

        assert_eq!(pattern_symbol_label(&record), "Point { x, y }");
        assert_eq!(
            pattern_symbol_label(&spread),
            "User { role: \"admin\", name, ...profile }"
        );
        assert_eq!(pattern_symbol_label(&list_cons), "[head | tail]");
        assert_eq!(
            pattern_symbol_label(&enum_variant),
            "ParseError::Message(message)"
        );

        for label in [
            pattern_symbol_label(&record),
            pattern_symbol_label(&spread),
            pattern_symbol_label(&list_cons),
            pattern_symbol_label(&enum_variant),
        ] {
            assert!(!label.contains("complex_pattern"));
            assert!(!label.contains("tuple"));
            assert!(!label.contains("guard"));
        }
    }

    #[test]
    fn document_symbols_show_binding_patterns_without_placeholders() {
        let text = "val Point { x, y } = point\nval [head | tail] = items\n";
        let (_, ast) = parse_program(text).expect("test program should parse");

        let symbols = RestrictLanguageServer::extract_document_symbols(&ast, text);
        let symbol_names = symbols
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>();

        assert!(symbol_names.contains(&"Point { x, y }"));
        assert!(symbol_names.contains(&"[head | tail]"));
        assert!(!symbol_names.contains(&"complex_pattern"));

        for symbol in symbols {
            let line = text
                .lines()
                .nth(symbol.selection_range.start.line as usize)
                .expect("selection range should point at a source line");
            let selected = &line[symbol.selection_range.start.character as usize
                ..symbol.selection_range.end.character as usize];
            assert_eq!(selected, symbol.name);
        }
    }

    #[test]
    fn exported_enum_symbols_hover_and_variant_definitions_are_available() {
        let text = r#"pub enum ParseError {
    Empty
    Message(String)
}

fun message_error: (message: String) -> ParseError = {
    message |> ParseError::Message
}
"#;
        let ast = parse_lsp_test_program(text);

        let symbols = RestrictLanguageServer::extract_document_symbols(&ast, text);
        let enum_symbol = symbols
            .iter()
            .find(|symbol| symbol.name == "ParseError")
            .expect("exported enum should have a document symbol");
        assert_eq!(enum_symbol.kind, SymbolKind::ENUM);
        assert_eq!(
            enum_symbol.detail.as_deref(),
            Some("Closed enum with 2 variants")
        );

        assert_eq!(
            enum_hover_info(&ast, "ParseError").as_deref(),
            Some("**enum ParseError**\n\nClosed enum with 2 variants.")
        );
        assert_eq!(
            enum_hover_info(&ast, "Message").as_deref(),
            Some("**ParseError::Message(String)**\n\nPayload enum variant.")
        );

        let uri = Url::parse("file:///tmp/restrict/enum.rl").unwrap();
        let reference = position_of_word(text, "Message", 1);
        let definition =
            RestrictLanguageServer::find_definition_at_position(&uri, &ast, text, &reference)
                .expect("qualified enum variant should resolve to its declaration");
        assert_eq!(definition.uri, uri);
        assert_eq!(definition.range.start, Position::new(2, 4));
        assert_eq!(definition.range.end, Position::new(2, 11));
    }

    #[test]
    fn form_symbols_hover_and_definitions_are_available() {
        let text = r#"pub form Showable {
    fun show: (self: Self) -> String
    fun size: (self: Self) -> Int32
}

record Widget { label: String }

Widget takes Showable {
    fun show: (self: Widget) -> String = { self.label }
    fun size: (self: Widget) -> Int32 = { 1 }
}

fun render: <T of Showable>(value: T) -> String = {
    (value) show
}
"#;
        let ast = parse_lsp_test_program(text);

        let symbols = RestrictLanguageServer::extract_document_symbols(&ast, text);
        let form_symbol = symbols
            .iter()
            .find(|symbol| symbol.name == "Showable")
            .expect("public form should have a document symbol");
        assert_eq!(form_symbol.kind, SymbolKind::INTERFACE);
        assert_eq!(
            form_symbol.detail.as_deref(),
            Some("Form with 2 required methods")
        );
        let children = form_symbol
            .children
            .as_ref()
            .expect("form methods should be nested symbols");
        assert_eq!(
            children
                .iter()
                .map(|child| (child.name.as_str(), child.kind))
                .collect::<Vec<_>>(),
            vec![("show", SymbolKind::METHOD), ("size", SymbolKind::METHOD)]
        );

        assert_eq!(
            form_hover_info(&ast, "Showable").as_deref(),
            Some("**form Showable**\n\nCompile-time contract with 2 required methods.")
        );

        let uri = Url::parse("file:///tmp/restrict/form.rl").unwrap();
        let bound_reference = position_of_word(text, "Showable", 2);
        let definition =
            RestrictLanguageServer::find_definition_at_position(&uri, &ast, text, &bound_reference)
                .expect("an of constraint should resolve to the local form declaration");
        assert_eq!(definition.range.start, Position::new(0, 9));
        assert_eq!(definition.range.end, Position::new(0, 17));
    }

    #[test]
    fn imported_form_definition_does_not_jump_to_a_current_file_use() {
        let resolved_source = r#"form Showable {
    fun show: (self: Self) -> String
}
fun render: <T of Showable>(value: T) -> String = { (value) show }
"#;
        let ast = parse_lsp_test_program(resolved_source);
        let current_text = "fun render: <T of Showable>(value: T) -> String = { (value) show }\n";
        let uri = Url::parse("file:///tmp/restrict/imported-form.rl").unwrap();
        let reference = position_of_word(current_text, "Showable", 0);

        assert!(RestrictLanguageServer::find_definition_at_position(
            &uri,
            &ast,
            current_text,
            &reference,
        )
        .is_none());
    }

    #[test]
    fn qualified_enum_lsp_resolution_keeps_same_named_variants_distinct() {
        let text = r#"enum A {
    Ready
}

enum B {
    // Ready in this comment is not a declaration or reference.
    Ready
}

fun from_a: () -> A = { () A::Ready }
fun from_b: () -> B = { () B::Ready }
fun from_b_again: () -> B = { () B::Ready }
"#;
        let ast = parse_lsp_test_program(text);

        assert!(
            enum_hover_info(&ast, "Ready").is_none(),
            "a bare shared variant name must not pick the first enum"
        );
        assert_eq!(
            enum_variant_hover_info(&ast, "B", "Ready").as_deref(),
            Some("**B::Ready**\n\nPayload-free enum variant.")
        );

        let uri = Url::parse("file:///tmp/restrict/shared-variant.rl").unwrap();
        let reference = position_of_word(text, "Ready", 4);
        let definition =
            RestrictLanguageServer::find_definition_at_position(&uri, &ast, text, &reference)
                .expect("B::Ready should resolve to B's declaration");
        assert_eq!(definition.range.start, Position::new(6, 4));
        assert_eq!(definition.range.end, Position::new(6, 9));

        let references =
            RestrictLanguageServer::find_references_at_position(&uri, &ast, text, &reference, true);
        assert_eq!(
            references
                .iter()
                .map(|location| location.range.start.line)
                .collect::<Vec<_>>(),
            vec![6, 10, 11]
        );
    }

    #[test]
    fn imported_enum_definition_does_not_fall_back_to_a_current_file_use() {
        let resolved_source = r#"enum Status { Ready }
fun current: () -> Status = { () Status::Ready }
"#;
        let ast = parse_lsp_test_program(resolved_source);
        let current_text = "fun current: () -> Status = { () Status::Ready }\n";
        let uri = Url::parse("file:///tmp/restrict/import-user.rl").unwrap();
        let reference = position_of_word(current_text, "Ready", 0);

        assert!(
            RestrictLanguageServer::find_definition_at_position(
                &uri,
                &ast,
                current_text,
                &reference,
            )
            .is_none(),
            "an imported enum needs a cross-document location, not its current-file use site"
        );
    }

    #[test]
    fn definition_locations_use_document_uri() {
        let text = "fun double: (x: Int32) -> Int32 = {\n    x\n}\n\nval result = 21 |> double\n";
        let ast = parse_lsp_test_program(text);
        let uri = Url::parse("file:///tmp/restrict/example.rl").unwrap();
        let position = position_of_word(text, "double", 1);

        let location =
            RestrictLanguageServer::find_definition_at_position(&uri, &ast, text, &position)
                .expect("definition should be found");

        assert_eq!(location.uri, uri);
        assert_ne!(location.uri.as_str(), "file://current");
    }

    #[test]
    fn reference_locations_use_document_uri() {
        let text = "fun double: (x: Int32) -> Int32 = {\n    x\n}\n\nval result = 21 |> double\n";
        let ast = parse_lsp_test_program(text);
        let uri = Url::parse("file:///tmp/restrict/example.rl").unwrap();
        let position = position_of_word(text, "double", 1);

        let references =
            RestrictLanguageServer::find_references_at_position(&uri, &ast, text, &position, true);

        assert_eq!(references.len(), 2);
        for reference in references {
            assert_eq!(reference.uri, uri);
            assert_ne!(reference.uri.as_str(), "file://current");
        }
    }

    #[test]
    fn definition_and_reference_positions_use_utf16_coordinates() {
        let text = "fun consume: (value: String) -> () = { () }\n\
fun main: () -> () = {\n\
    \"🦀\" |> consume\n\
}\n";
        let ast = parse_lsp_test_program(text);
        let uri = Url::parse("file:///tmp/restrict/unicode.rl").unwrap();
        let use_line = text.lines().nth(2).expect("use line");
        let use_byte = use_line.find("consume").expect("consume use");
        let use_character = byte_to_character(use_line, use_byte) as u32;
        let position = Position::new(2, use_character);

        let definition =
            RestrictLanguageServer::find_definition_at_position(&uri, &ast, text, &position)
                .expect("definition should be found");
        assert_eq!(definition.range.start, Position::new(0, 4));

        let references =
            RestrictLanguageServer::find_references_at_position(&uri, &ast, text, &position, true);
        assert!(references
            .iter()
            .any(|location| location.range.start == Position::new(2, use_character)));
    }

    #[test]
    fn v001_capabilities_advertise_only_implemented_language_features() {
        let capabilities = restrict_server_capabilities();

        assert!(capabilities.definition_provider.is_some());
        assert!(capabilities.references_provider.is_some());
        assert!(capabilities.hover_provider.is_some());
        assert!(capabilities.completion_provider.is_some());
        assert!(capabilities.semantic_tokens_provider.is_some());
        assert!(capabilities.document_symbol_provider.is_some());

        assert!(capabilities.document_highlight_provider.is_none());
        assert!(capabilities.workspace_symbol_provider.is_none());
        assert!(capabilities.code_action_provider.is_none());
        assert!(capabilities.code_lens_provider.is_some());
        assert!(capabilities.inlay_hint_provider.is_some());
        assert!(capabilities.document_formatting_provider.is_some());
        assert!(capabilities.document_range_formatting_provider.is_none());
        assert!(capabilities.document_on_type_formatting_provider.is_none());
        assert!(capabilities.rename_provider.is_none());
        assert!(capabilities.declaration_provider.is_none());
        assert!(capabilities.signature_help_provider.is_none());

        let semantic_options = semantic_token_options(&capabilities);
        assert!(
            semantic_options.range.is_none(),
            "semantic token range requests are not implemented in v0.0.1"
        );
        assert_eq!(
            semantic_options.legend.token_types[SEMANTIC_TOKEN_KEYWORD as usize],
            SemanticTokenType::KEYWORD
        );
    }

    #[test]
    fn lsp_formatting_produces_canonical_full_document_edit() {
        let messy = "fun main: () -> Int32 = {\nval x=1+2;\nx\n}\n";
        let edits = format_document_edits(messy).expect("valid source should format");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].range.start, Position::new(0, 0));
        assert_eq!(edits[0].range.end, Position::new(4, 0));
        assert_eq!(
            edits[0].new_text,
            "fun main: () -> Int32 = {\n    val x = 1 + 2;\n    x\n}\n"
        );

        let clean_edits =
            format_document_edits(&edits[0].new_text).expect("clean source should succeed");
        assert!(clean_edits.is_empty());
    }

    #[test]
    fn lsp_diagnostics_locate_affine_and_undefined_variable_errors() {
        let source =
            "fun main: () -> String = {\n    val raw = \"abc\";\n    val a = raw;\n    raw\n}\n";
        let uri = Url::parse("file:///tmp/affine.rl").unwrap();
        let diagnostics = collect_diagnostics_for_source(&uri, source);
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("first used at line 3"));
        assert_eq!(diagnostics[0].range.start, Position::new(3, 4));

        let undef_source = "fun main: () -> Int32 = {\n    missing_var\n}\n";
        let undef_uri = Url::parse("file:///tmp/undef.rl").unwrap();
        let undef_diags = collect_diagnostics_for_source(&undef_uri, undef_source);
        assert_eq!(undef_diags.len(), 1);
        assert_eq!(undef_diags[0].range.start, Position::new(1, 4));
    }

    #[test]
    fn workspace_index_resolves_imported_definitions_and_references() {
        let directory = std::env::temp_dir().join(format!(
            "restrict-lsp-workspace-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("index")
        ));
        std::fs::create_dir_all(&directory).expect("create LSP workspace");
        let release_path = directory.join("release.rl");
        let main_path = directory.join("main.rl");
        let release = "pub fun score: (value: Int32) -> Int32 = { value }\n\
pub enum Status { Ready, Failed(String) }\n";
        let main = "import release.{score, Status}\n\
fun main: () -> Int32 = {\n\
    41 |> score\n\
}\n";
        std::fs::write(&release_path, release).expect("write imported module");
        std::fs::write(&main_path, main).expect("write root module");
        let main_uri = Url::from_file_path(&main_path).expect("main URI");
        let release_uri = Url::from_file_path(
            std::fs::canonicalize(&release_path).expect("canonical release path"),
        )
        .expect("release URI");
        let documents = HashMap::from([(main_uri.clone(), main.to_string())]);
        let index = WorkspaceIndex::build(&main_uri, main, &documents);

        let use_position = position_of_word(main, "score", 1);
        let definition = index
            .resolve_symbol_at(&main_uri, use_position)
            .expect("imported score should resolve");
        assert_eq!(definition.key.uri, release_uri);
        assert_eq!(definition.range.start, Position::new(0, 8));

        let references = index.references_to(&definition.key, false);
        assert!(references.iter().any(|location| {
            location.uri == main_uri && location.range.start == position_of_word(main, "score", 0)
        }));
        assert!(references.iter().any(|location| {
            location.uri == main_uri && location.range.start == position_of_word(main, "score", 1)
        }));

        std::fs::remove_dir_all(directory).expect("remove LSP workspace");
    }

    #[test]
    fn completion_survives_incomplete_input_and_only_exposes_imported_api() {
        let directory =
            std::env::temp_dir().join(format!("restrict-lsp-completion-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("create completion workspace");
        let release_path = directory.join("release.rl");
        let main_path = directory.join("main.rl");
        let release = "pub enum Status { Ready, Failed(String) }\n\
enum Internal { Hidden }\n";
        let main = "import release.{Status}\n\
fun main: () -> Status = {\n\
    Status::\n\
}\n";
        std::fs::write(&release_path, release).expect("write completion module");
        std::fs::write(&main_path, main).expect("write completion root");
        let uri = Url::from_file_path(&main_path).expect("main URI");
        let documents = HashMap::from([(uri.clone(), main.to_string())]);
        let index = WorkspaceIndex::build(&uri, main, &documents);
        let position = Position::new(
            2,
            main.lines().nth(2).unwrap().encode_utf16().count() as u32,
        );
        assert_eq!(
            identifier_prefix_before_cursor(main, position),
            Some(("Status".to_string(), String::new()))
        );
        let labels = contextual_completions(&index, &uri, main, position)
            .into_iter()
            .map(|item| item.label)
            .collect::<Vec<_>>();

        assert_eq!(labels, vec!["Status::Ready", "Status::Failed"]);
        assert!(!labels.iter().any(|label| label.contains("Hidden")));

        std::fs::remove_dir_all(directory).expect("remove completion workspace");
    }

    #[test]
    fn completion_tracks_lexical_bindings_at_the_cursor() {
        let source = "fun main: () -> Int32 = {\n\
    val visible: Int32 = 1\n\
    { val expired: Int32 = 2; expired }\n\
    vis\n\
}\n";
        let uri = Url::parse("untitled:scope.rl").expect("untitled URI");
        let index = WorkspaceIndex::single_file(&uri, source);
        let position = Position::new(
            3,
            source.lines().nth(3).unwrap().encode_utf16().count() as u32,
        );
        assert!(
            enclosing_function_scope(source, position).is_some(),
            "scope: {:?}, offset: {:?}",
            enclosing_function_scope(source, position),
            cursor_offset(source, position)
        );
        let labels = contextual_completions(&index, &uri, source, position)
            .into_iter()
            .map(|item| item.label)
            .collect::<HashSet<_>>();

        assert!(labels.contains("visible"));
        assert!(!labels.contains("expired"));
        assert!(
            !labels.contains("record"),
            "body completion must hide top-level APIs"
        );
    }

    #[test]
    fn completion_filters_fields_and_pipe_apis_by_receiver_type() {
        let source = "record Point { x: Int32, label: String }\n\
fun increment: (value: Int32) -> Int32 = { value + 1 }\n\
fun uppercase: (value: String) -> String = { value }\n\
fun point_x: (point: Point) -> Int32 = { point.x }\n\
fun main: (value: Int32) -> Int32 = { value |> increment }\n";
        let uri = Url::parse("untitled:typed-completion.rl").expect("untitled URI");
        let index = WorkspaceIndex::single_file(&uri, source);

        let field_line = source.lines().nth(3).expect("field line");
        let dot = field_line.find("point.x").expect("field access") + "point.".len();
        let fields = contextual_completions(
            &index,
            &uri,
            source,
            Position::new(3, byte_to_character(field_line, dot) as u32),
        )
        .into_iter()
        .map(|item| item.label)
        .collect::<HashSet<_>>();
        assert_eq!(
            fields,
            HashSet::from(["x".to_string(), "label".to_string()])
        );

        let pipe_line = source.lines().nth(4).expect("pipe line");
        let verb = pipe_line.find("increment").expect("pipe verb");
        let apis = contextual_completions(
            &index,
            &uri,
            source,
            Position::new(4, byte_to_character(pipe_line, verb) as u32),
        )
        .into_iter()
        .map(|item| item.label)
        .collect::<HashSet<_>>();
        assert!(apis.contains("increment"));
        assert!(apis.contains("abs"));
        assert!(!apis.contains("uppercase"));
        assert!(!apis.contains("record"));
    }

    #[test]
    fn inlay_hints_cover_bindings_returns_and_call_parameters() {
        let source = "fun add: (left: Int32, right: Int32) -> Int32 = { left + right }\n\
fun apply: (value: Int32, transform: Int32 -> Int32) -> Int32 = { value |> transform }\n\
fun main: () = {\n\
    val total = (1, 2) add\n\
    (total, |item| item + 1) apply\n\
}\n";
        let uri = Url::parse("file:///tmp/restrict/inlay.rl").expect("file URI");
        let hints = compute_inlay_hints(
            &uri,
            source,
            Range::new(Position::new(0, 0), Position::new(10, 0)),
        );
        let labels = hints
            .iter()
            .map(|hint| match &hint.label {
                InlayHintLabel::String(label) => label.as_str(),
                InlayHintLabel::LabelParts(_) => "parts",
            })
            .collect::<Vec<_>>();

        assert!(
            labels.iter().filter(|label| **label == ": Int32").count() >= 2,
            "binding and inferred lambda parameter types should both be hinted: {labels:?}"
        );
        assert!(labels.contains(&"-> Int32"));
        assert!(labels.contains(&"left:"));
        assert!(labels.contains(&"right:"));
    }

    #[test]
    fn semantic_token_type_constants_match_server_legend() {
        let capabilities = restrict_server_capabilities();
        let legend = semantic_token_legend(&capabilities);

        assert_eq!(
            legend.token_types[SEMANTIC_TOKEN_KEYWORD as usize],
            SemanticTokenType::KEYWORD
        );
        assert_eq!(
            legend.token_types[SEMANTIC_TOKEN_STRING as usize],
            SemanticTokenType::STRING
        );
        assert_eq!(
            legend.token_types[SEMANTIC_TOKEN_NUMBER as usize],
            SemanticTokenType::NUMBER
        );
        assert_eq!(
            legend.token_types[SEMANTIC_TOKEN_OPERATOR as usize],
            SemanticTokenType::OPERATOR
        );
    }

    #[test]
    fn semantic_tokens_decode_to_absolute_positions_across_lines() {
        let text =
            "fun id: (x: Int32) -> Int32 = {\n    x\n}\nval answer = 42\nval message = \"ok\"\n";
        let ast = parse_lsp_test_program(text);

        let tokens = RestrictLanguageServer::generate_semantic_tokens(&ast, text);
        let decoded = decode_semantic_tokens(&tokens);

        assert!(decoded.contains(&(0, 0, 3, SEMANTIC_TOKEN_KEYWORD)));
        assert!(decoded.contains(&(3, 0, 3, SEMANTIC_TOKEN_KEYWORD)));
        assert!(decoded.contains(&(3, 13, 2, SEMANTIC_TOKEN_NUMBER)));
        assert!(decoded.contains(&(4, 0, 3, SEMANTIC_TOKEN_KEYWORD)));
        assert!(decoded.contains(&(4, 14, 4, SEMANTIC_TOKEN_STRING)));
    }

    #[test]
    fn semantic_tokens_ignore_keywords_inside_comments() {
        let text = "// fun val form\n/* takes\nof */\nval answer = 42\n";
        let ast = parse_lsp_test_program(text);

        let tokens = RestrictLanguageServer::generate_semantic_tokens(&ast, text);
        let decoded = decode_semantic_tokens(&tokens);

        assert_eq!(
            decoded
                .iter()
                .filter(|(_, _, _, token_type)| *token_type == SEMANTIC_TOKEN_KEYWORD)
                .collect::<Vec<_>>(),
            vec![&(3, 0, 3, SEMANTIC_TOKEN_KEYWORD)]
        );
    }

    #[test]
    fn semantic_tokens_use_utf16_columns_and_lengths() {
        let text = "val greeting = \"🦀\"\nval answer = 1.5e2\n";
        let ast = parse_lsp_test_program(text);

        let tokens = RestrictLanguageServer::generate_semantic_tokens(&ast, text);
        let decoded = decode_semantic_tokens(&tokens);

        assert!(decoded.contains(&(0, 15, 4, SEMANTIC_TOKEN_STRING)));
        assert!(decoded.contains(&(1, 13, 5, SEMANTIC_TOKEN_NUMBER)));
    }

    #[test]
    fn form_surface_words_are_semantic_keywords_with_identifier_boundaries() {
        assert_eq!(
            RestrictLanguageServer::classify_token_at_position("form Showable", 0),
            Some((4, SEMANTIC_TOKEN_KEYWORD))
        );
        assert_eq!(
            RestrictLanguageServer::classify_token_at_position("Widget takes Showable", 7),
            Some((5, SEMANTIC_TOKEN_KEYWORD))
        );
        assert_eq!(
            RestrictLanguageServer::classify_token_at_position("T of Showable", 2),
            Some((2, SEMANTIC_TOKEN_KEYWORD))
        );
        assert_eq!(
            RestrictLanguageServer::classify_token_at_position("of_form", 0),
            None
        );
        assert_eq!(
            RestrictLanguageServer::classify_token_at_position("not_of", 4),
            None
        );
        assert_eq!(
            RestrictLanguageServer::classify_token_at_position("value42", 5),
            None
        );
    }

    #[tokio::test]
    async fn hover_remains_available_while_the_document_has_type_errors() {
        let source = "fun main: () -> Int32 = { \"wrong\" }\n";
        let uri = Url::parse("untitled:type-error.rl").expect("valid URI");
        let (service, _socket) = LspService::new(RestrictLanguageServer::new);
        service
            .inner()
            .documents
            .write()
            .unwrap()
            .insert(uri.clone(), source.to_string());

        let hover = service
            .inner()
            .hover(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri },
                    position: Position::new(0, 1),
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .expect("hover request should succeed")
            .expect("fun keyword should have hover content");

        assert!(matches!(hover.contents, HoverContents::Markup(_)));
    }

    fn assert_no_legacy_public_syntax(text: &str) {
        for word in ["let", "fn", "Unit", "Bool"] {
            assert!(
                !contains_word(text, word),
                "legacy public syntax `{word}` in LSP text: {text}"
            );
        }
    }

    fn assert_no_function_first_signature(detail: &str) {
        let Some((name, _signature)) = detail
            .strip_prefix("fun ")
            .and_then(|rest| rest.split_once(':'))
        else {
            return;
        };

        assert!(
            !detail.contains(&format!("{}(", name.trim())),
            "function-first signature in LSP detail: {detail}"
        );
    }

    fn contains_word(text: &str, word: &str) -> bool {
        text.match_indices(word).any(|(index, _)| {
            let before = text[..index].chars().next_back();
            let after = text[index + word.len()..].chars().next();

            before.is_none_or(|char| !is_word_char(char))
                && after.is_none_or(|char| !is_word_char(char))
        })
    }

    fn is_word_char(char: char) -> bool {
        char == '_' || char.is_ascii_alphanumeric()
    }

    fn parse_lsp_test_program(text: &str) -> crate::ast::Program {
        let (remaining, ast) = parse_program(text).expect("test program should parse");
        assert!(
            remaining.trim().is_empty(),
            "test program left unparsed input: {remaining:?}"
        );
        ast
    }

    async fn execute_lsp_test_command(command: &str, uri: Url, source: &str) -> serde_json::Value {
        let (service, _socket) = LspService::new(RestrictLanguageServer::new);
        service
            .inner()
            .documents
            .write()
            .unwrap()
            .insert(uri.clone(), source.to_string());

        service
            .inner()
            .execute_command(ExecuteCommandParams {
                command: command.to_string(),
                arguments: vec![serde_json::Value::String(uri.to_string())],
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .expect("execute command should not return a JSON-RPC error")
            .expect("execute command should return a JSON value")
    }

    fn position_of_word(text: &str, word: &str, occurrence: usize) -> Position {
        let mut seen = 0;
        for (line_index, line) in text.lines().enumerate() {
            let mut search_start = 0;
            while let Some(offset) = line[search_start..].find(word) {
                if seen == occurrence {
                    return Position::new(line_index as u32, (search_start + offset) as u32);
                }
                seen += 1;
                search_start += offset + word.len();
            }
        }

        panic!("word `{word}` occurrence {occurrence} not found in test source");
    }

    fn semantic_token_legend(capabilities: &ServerCapabilities) -> &SemanticTokensLegend {
        &semantic_token_options(capabilities).legend
    }

    fn semantic_token_options(capabilities: &ServerCapabilities) -> &SemanticTokensOptions {
        match capabilities
            .semantic_tokens_provider
            .as_ref()
            .expect("semantic tokens should be advertised")
        {
            SemanticTokensServerCapabilities::SemanticTokensOptions(options) => options,
            SemanticTokensServerCapabilities::SemanticTokensRegistrationOptions(options) => {
                &options.semantic_tokens_options
            }
        }
    }

    fn decode_semantic_tokens(tokens: &[SemanticToken]) -> Vec<(u32, u32, u32, u32)> {
        let mut decoded = Vec::new();
        let mut line = 0;
        let mut start = 0;

        for token in tokens {
            line += token.delta_line;
            if token.delta_line == 0 {
                start += token.delta_start;
            } else {
                start = token.delta_start;
            }
            decoded.push((line, start, token.length, token.token_type));
        }

        decoded
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for RestrictLanguageServer {
    async fn initialize(&self, _: InitializeParams) -> Result<InitializeResult> {
        Ok(InitializeResult {
            capabilities: restrict_server_capabilities(),
            server_info: Some(ServerInfo {
                name: "Restrict Language Server".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "Restrict Language Server initialized!")
            .await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        let text = params.text_document.text.clone();

        {
            let mut documents = self.documents.write().unwrap();
            documents.insert(uri.clone(), text.clone());
        }

        let diagnostics = self.get_diagnostics(&uri, &text);

        self.client
            .publish_diagnostics(uri, diagnostics, Some(params.text_document.version))
            .await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri.clone();

        if let Some(change) = params.content_changes.into_iter().next() {
            {
                let mut documents = self.documents.write().unwrap();
                documents.insert(uri.clone(), change.text.clone());
            }

            let diagnostics = self.get_diagnostics(&uri, &change.text);

            self.client
                .publish_diagnostics(uri, diagnostics, Some(params.text_document.version))
                .await;
        }
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        self.client
            .log_message(
                MessageType::INFO,
                format!("File saved: {}", params.text_document.uri),
            )
            .await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        {
            let mut documents = self.documents.write().unwrap();
            documents.remove(&params.text_document.uri);
        }
        self.client
            .publish_diagnostics(params.text_document.uri, Vec::new(), None)
            .await;
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = &params.text_document_position_params.position;

        let documents = self.documents.read().unwrap();
        if let Some(text) = documents.get(uri) {
            // Hover descriptions are syntax and declaration based, so keep
            // them available even when the document currently has type errors.
            if let Ok(ast) = self.parse_and_resolve_program(uri, text) {
                if let Some(hover_info) = self.get_hover_info(&ast, text, position) {
                    return Ok(Some(Hover {
                        contents: HoverContents::Markup(MarkupContent {
                            kind: MarkupKind::Markdown,
                            value: hover_info,
                        }),
                        range: None,
                    }));
                }
            }
        }

        Ok(None)
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let documents = self.documents.read().unwrap().clone();
        let Some(text) = documents.get(uri) else {
            return Ok(Some(CompletionResponse::Array(builtin_completion_items())));
        };
        let index = WorkspaceIndex::build_import_closure(uri, text, &documents);
        Ok(Some(CompletionResponse::Array(contextual_completions(
            &index, uri, text, position,
        ))))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = &params.text_document_position_params.position;

        let documents = self.documents.read().unwrap().clone();
        if let Some(text) = documents.get(uri) {
            let index = WorkspaceIndex::build_import_closure(uri, text, &documents);
            if let Some(definition) = index.resolve_symbol_at(uri, *position) {
                return Ok(Some(GotoDefinitionResponse::Scalar(Location::new(
                    definition.key.uri.clone(),
                    definition.range,
                ))));
            }
        }

        Ok(None)
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = &params.text_document_position.position;

        let documents = self.documents.read().unwrap().clone();
        if let Some(text) = documents.get(uri) {
            let index = WorkspaceIndex::build(uri, text, &documents);
            if let Some(definition) = index.resolve_symbol_at(uri, *position) {
                let references =
                    index.references_to(&definition.key, params.context.include_declaration);
                return Ok((!references.is_empty()).then_some(references));
            }
        }

        Ok(None)
    }

    async fn document_highlight(
        &self,
        _: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        Ok(None)
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = &params.text_document.uri;

        let documents = self.documents.read().unwrap();
        if let Some(text) = documents.get(uri) {
            if let Ok(ast) = self.parse_and_resolve_program(uri, text) {
                let symbols = Self::extract_document_symbols(&ast, text);
                if !symbols.is_empty() {
                    return Ok(Some(DocumentSymbolResponse::Nested(symbols)));
                }
            }
        }

        Ok(None)
    }

    async fn symbol(&self, _: WorkspaceSymbolParams) -> Result<Option<Vec<SymbolInformation>>> {
        Ok(None)
    }

    async fn code_action(&self, _: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        Ok(None)
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        let uri = &params.text_document.uri;
        let documents = self.documents.read().unwrap().clone();
        let Some(text) = documents.get(uri) else {
            return Ok(None);
        };
        let index = WorkspaceIndex::build(uri, text, &documents);
        let Some(file) = index.files.get(uri) else {
            return Ok(None);
        };
        let lenses = file
            .definitions
            .iter()
            .filter(|definition| definition.kind != IndexedSymbolKind::EnumVariant)
            .map(|definition| {
                let references = index.references_to(&definition.key, false);
                let title = match references.len() {
                    1 => "1 reference".to_string(),
                    count => format!("{count} references"),
                };
                CodeLens {
                    range: definition.range,
                    command: Some(Command {
                        title,
                        command: "editor.action.showReferences".to_string(),
                        arguments: Some(vec![
                            serde_json::json!(definition.key.uri),
                            serde_json::json!(definition.range.start),
                            serde_json::json!(references),
                        ]),
                    }),
                    data: None,
                }
            })
            .collect::<Vec<_>>();
        Ok((!lenses.is_empty()).then_some(lenses))
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        let uri = &params.text_document.uri;
        let documents = self.documents.read().unwrap();
        let Some(text) = documents.get(uri) else {
            return Ok(None);
        };
        let hints = compute_inlay_hints(uri, text, params.range);
        Ok((!hints.is_empty()).then_some(hints))
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let uri = &params.text_document.uri;
        let text = {
            let documents = self.documents.read().unwrap();
            documents.get(uri).cloned()
        };
        let Some(text) = text else {
            return Ok(None);
        };
        Ok(format_document_edits(&text))
    }

    async fn range_formatting(
        &self,
        _: DocumentRangeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        Ok(None)
    }

    async fn on_type_formatting(
        &self,
        _: DocumentOnTypeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        Ok(None)
    }

    async fn rename(&self, _: RenameParams) -> Result<Option<WorkspaceEdit>> {
        Ok(None)
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let uri = &params.text_document.uri;

        let documents = self.documents.read().unwrap();
        if let Some(text) = documents.get(uri) {
            if let Ok(ast) = self.parse_and_resolve_program(uri, text) {
                let tokens = Self::generate_semantic_tokens(&ast, text);
                if !tokens.is_empty() {
                    return Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
                        result_id: None,
                        data: tokens,
                    })));
                }
            }
        }

        Ok(None)
    }

    async fn semantic_tokens_range(
        &self,
        _: SemanticTokensRangeParams,
    ) -> Result<Option<SemanticTokensRangeResult>> {
        Ok(None)
    }

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        match params.command.as_str() {
            "restrict.lsp.compile" => {
                // Get the active document URI from arguments
                if let Some(args) = params.arguments.first() {
                    if let Some(uri_str) = args.as_str() {
                        if let Ok(uri) = Url::parse(uri_str) {
                            let text = {
                                let documents = self.documents.read().unwrap();
                                documents.get(&uri).cloned()
                            };

                            if let Some(text) = text {
                                // Parse and resolve imports before type checking/codegen.
                                match self.parse_and_resolve_program(&uri, &text) {
                                    Ok(ast) => {
                                        // Type check
                                        let mut type_checker = crate::TypeChecker::new();
                                        if let Err(e) = type_checker.check_program(&ast) {
                                            return Ok(Some(serde_json::json!({
                                                "success": false,
                                                "message": sanitize_lsp_diagnostic_text(&format_type_error_at(&text, &e, type_checker.error_span()))
                                            })));
                                        }
                                        if let Err(e) =
                                            check_v001_release_surface(&ast, &type_checker)
                                        {
                                            return Ok(Some(serde_json::json!({
                                                "success": false,
                                                "message": format_release_surface_error(&text, &e)
                                            })));
                                        }

                                        let checked_ir = match crate::ir::builder::build_checked_ir(
                                            &ast,
                                            &type_checker,
                                        ) {
                                            Ok(checked_ir) => checked_ir,
                                            Err(_) => {
                                                return Ok(Some(serde_json::json!({
                                                    "success": false,
                                                    "message": "Code generation error: Invalid checked compiler state: construction failed"
                                                })));
                                            }
                                        };

                                        // Generate WASM
                                        let (wasm_result, has_globals) = {
                                            let mut codegen = crate::WasmCodeGen::new();
                                            let result =
                                                codegen.generate_checked(&ast, &checked_ir);
                                            let has_globals = ast.declarations.iter().any(|d| {
                                                matches!(d, crate::ast::TopDecl::Binding(_))
                                            });
                                            (result, has_globals)
                                        };

                                        match wasm_result {
                                            Ok(wasm_text) => {
                                                // Save the WAT file
                                                if let Ok(file_path) = uri.to_file_path() {
                                                    let wat_path = file_path.with_extension("wat");
                                                    match std::fs::write(&wat_path, &wasm_text) {
                                                        Ok(_) => {
                                                            let message = if has_globals {
                                                                format!("Compilation successful with global bindings emitted. Output: {}", wat_path.display())
                                                            } else {
                                                                format!("Compilation successful. Output: {}", wat_path.display())
                                                            };

                                                            self.client
                                                                .log_message(
                                                                    MessageType::INFO,
                                                                    format!(
                                                                        "Saved WAT to: {}",
                                                                        wat_path.display()
                                                                    ),
                                                                )
                                                                .await;

                                                            return Ok(Some(serde_json::json!({
                                                                "success": true,
                                                                "message": message,
                                                                "output": wat_path.to_string_lossy()
                                                            })));
                                                        }
                                                        Err(e) => {
                                                            return Ok(Some(serde_json::json!({
                                                                "success": false,
                                                                "message": format!("Failed to save WAT file: {}", e)
                                                            })));
                                                        }
                                                    }
                                                } else {
                                                    return Ok(Some(serde_json::json!({
                                                        "success": false,
                                                        "message": "Failed to convert URI to file path"
                                                    })));
                                                }
                                            }
                                            Err(e) => {
                                                return Ok(Some(serde_json::json!({
                                                    "success": false,
                                                    "message": format!("Code generation error: {}", e)
                                                })));
                                            }
                                        }
                                    }
                                    Err(message) => {
                                        return Ok(Some(serde_json::json!({
                                            "success": false,
                                            "message": message
                                        })));
                                    }
                                }
                            } else {
                                return Ok(Some(serde_json::json!({
                                    "success": false,
                                    "message": "File not found in LSP cache"
                                })));
                            }
                        }
                    }
                }
                Ok(Some(serde_json::json!({
                    "success": false,
                    "message": "No file URI provided"
                })))
            }
            "restrict.lsp.typeCheck" => {
                if let Some(args) = params.arguments.first() {
                    if let Some(uri_str) = args.as_str() {
                        if let Ok(uri) = Url::parse(uri_str) {
                            let text = {
                                let documents = self.documents.read().unwrap();
                                documents.get(&uri).cloned()
                            };

                            if let Some(text) = text {
                                let diagnostics = self.get_diagnostics(&uri, &text);

                                self.client
                                    .publish_diagnostics(uri.clone(), diagnostics.clone(), None)
                                    .await;

                                let success = diagnostics.is_empty();
                                return Ok(Some(serde_json::json!({
                                    "success": success,
                                    "message": if success { "Check and release validation passed" } else { "Check or release validation failed" },
                                    "diagnostics": diagnostics.len()
                                })));
                            }
                        }
                    }
                }
                Ok(Some(serde_json::json!({
                    "success": false,
                    "message": "No file URI provided"
                })))
            }
            "restrict.lsp.showAST" => {
                if let Some(args) = params.arguments.first() {
                    if let Some(uri_str) = args.as_str() {
                        if let Ok(uri) = Url::parse(uri_str) {
                            let text = {
                                let documents = self.documents.read().unwrap();
                                documents.get(&uri).cloned()
                            };

                            if let Some(text) = text {
                                match crate::parse_program(&text) {
                                    Ok((_, ast)) => {
                                        return Ok(Some(serde_json::json!({
                                            "success": true,
                                            "ast": format!("{:#?}", ast)
                                        })));
                                    }
                                    Err(e) => {
                                        return Ok(Some(serde_json::json!({
                                            "success": false,
                                            "message": format_parse_error(&text, e)
                                        })));
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(Some(serde_json::json!({
                    "success": false,
                    "message": "No file URI provided"
                })))
            }
            _ => Ok(None),
        }
    }
}

pub async fn start_lsp_server() {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    let (service, socket) = LspService::new(RestrictLanguageServer::new);
    Server::new(stdin, stdout, socket).serve(service).await;
}
