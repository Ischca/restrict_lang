# Restrict Language EBNF (Extended Backus-Naur Form)
Version: v-1.0 candidate

## 1. Lexical Elements

```ebnf
(* Basic Characters *)
any_char        = [\u0001-\u10FFFF] ;  (* any Unicode char except NUL *)
                                       (* lexer implements Unicode categories: L*, N*, etc. *)

(* Whitespace and Comments *)
inline_space    = " " | "\t" ;
newline         = "\r\n" | "\n" | "\r" ;
space           = inline_space | newline ;
line_comment    = "//" { any_char ^ "\n" } "\n" ;
block_comment   = "/*" { any_char ^ "*/" } "*/" ;  (* no nested comments *)
inline_comment  = "/*" { any_char ^ ( "*/" | "\n" | "\r" ) } "*/" ;
inline_gap      = { inline_space | inline_comment } ;  (* same-line gap; never crosses newline *)
lexeme_gap      = { space | line_comment | block_comment } ;  (* ZeroOrMore *)

(* Identifiers and Keywords *)
(* Conventions (see docs/NAMING_AND_SYNTAX_DECISIONS.md):
   - UpperCamelCase: types, records, enums, forms, contexts, variant constructors
   - snake_case: functions, methods, variables, parameters, fields, modules, lifetimes *)
letter          = "a".."z" | "A".."Z" ;
digit           = "0".."9" ;
ident_start     = letter | "_" ;
ident_continue  = ident_start | digit ;
identifier      = ident_start { ident_continue } ;

keyword         = "fun" | "val" | "mut" | "record" | "context" | "enum" | "impl"
                | "form" | "takes" | "of"
                | "match" | "then" | "else" | "while" | "break" | "continue"
                | "return" | "temporal" | "where" | "within"
                | "spawn" | "await" | "clone" | "freeze" | "pub" | "import"
                | "export" | "as" | "fatal" | "true" | "false" | "Some" | "None"
                | "with" | "lifetime" ;
                (* reserved for future: "macro", "effect", "trait", "type" *)

(* Numeric Literals *)
decimal_digit   = "0".."9" ;
hex_digit       = decimal_digit | "a".."f" | "A".."F" ;
int_literal     = "0x" hex_digit { hex_digit | "_" }
                | decimal_digit { decimal_digit | "_" } ;

float_literal   = decimal_digit { decimal_digit | "_" } "." decimal_digit { decimal_digit | "_" }
                  [ ("e" | "E") [ "+" | "-" ] decimal_digit { decimal_digit } ] ;

(* String and Character Literals *)
escape_seq      = "\\" ( "n" | "r" | "t" | "\\" | "\"" | "'" | "0" | "x" hex_digit hex_digit ) ;
string_literal  = "\"" { any_char ^ "\"" ^ "\\" | escape_seq } "\"" ;
char_literal    = "'"  ( any_char ^ "'" ^ "\\" | escape_seq ) "'" ;

(* Boolean and Unit *)
boolean_literal = "true" | "false" ;
unit_literal    = "()" ;

(* Operators *)
multiplicative_op = "*" | "/" | "%" ;
additive_op       = "+" | "-" ;
relational_op     = "<" | "<=" | ">" | ">=" ;
equality_op       = "==" | "!=" ;
logical_and_op    = "&&" ;
logical_or_op     = "||" ;
unary_op          = "!" | "-" ;
pipe_op           = "|>" ;
assign_op         = "=" ;
namespace_op      = "::" ;
```

## 2. Types and Constraints

```ebnf
(* Type Expressions *)
type                = simple_type | generic_type | temporal_type | func_type ;

simple_type         = identifier ;
generic_type        = identifier "<" type { "," type } ">" ;
temporal_var        = "~" identifier ;
temporal_type       = simple_type "<" temporal_var ">" ;
                      (* TAT: temporal types auto-cleanup when scope ends *)

func_type           = "|" [ type { "," type } ] "|" "->" type ;

(* Form bounds. Multiple required forms are intersections. *)
form_bounds         = "of" identifier { "+" identifier } ;

(* Temporal Constraints *)
temporal_constraint = temporal_var "within" temporal_var ;
where_clause        = "where" temporal_constraint { "," temporal_constraint } ;
```

## 3. Expressions

```ebnf
(* Expression Hierarchy - Lowest to Highest Precedence *)
expression          = pipe_expr ;

pipe_expr           = logical_or_expr { lexeme_gap pipe_op lexeme_gap pipe_stage
                                      | lexeme_gap fallback_stage } ;
                                                  (* explicit multi-line continuation via |> or ?? *)

fallback_stage      = "??" lexeme_gap fallback_rhs ;
                      (* same level as |>, left associative with it: a |> f ?? 0 |> g
                         is ((a |> f) ?? 0) |> g; the left side must be Option<T> *)

fallback_rhs        = ( logical_or_expr | ( "return" | return_label ) [ inline_gap expression ] | "break" | "continue" )
                      [ lexeme_gap fallback_stage_chain ] ;
fallback_stage_chain = "??" lexeme_gap fallback_rhs ;
                      (* a directly following ?? nests to the right: a ?? b ?? 0 is a ?? (b ?? 0);
                         a pipe ends the right side: a ?? b |> f ?? c is ((a ?? b) |> f) ?? c;
                         write a pipe in the right side with parentheses: a ?? (key |> load) *)

pipe_stage          = scope_block                              (* anonymous exact-once scope: one binder *)
                    | postfix_expr inline_gap scope_block
                      { inline_gap postfix_expr inline_gap scope_block }
                                                               (* scoped verb clause(s) *)
                    | logical_or_expr ;                        (* plain verb *)

scope_block         = [ block_label ] "{" [ "|" [ param_list ] "|" ] { statement } [ expression ] "}" ;
                      (* unheaded: binds the contextual focus `it` *)
block_label         = identifier "@" ;
                      (* one token, directly followed by "{": `name@{ ... }`. The
                         identifier is not a keyword. Because `name@` is a single
                         token, `value name@{ ... }` is never the application of a
                         function `name` to `value`. *)

arg_tuple           = "(" expression "," expression { "," expression } ")" ;
                      (* two or more values; an argument tuple is not a value *)

arg_tuple_pipe      = arg_tuple lexeme_gap pipe_op lexeme_gap postfix_expr
                      { inline_gap scope_block } ;
                      (* (a, b) |> verb == (a, b) verb; binds at call_expr precedence *)

multi_value_scope   = arg_tuple inline_gap scope_block
                    | arg_tuple lexeme_gap pipe_op lexeme_gap scope_block ;
                      (* one scope opened from several values: the scope_block must
                         have a header with exactly one binder per value; `it` and
                         `{ || ... }` are syntax errors here. Both spellings are the
                         same expression. *)

paren_value_scope   = "(" expression ")" inline_gap scope_block ;
                      (* a parenthesized value opens the ordinary anonymous scope:
                         unheaded (`it`) or exactly one binder *)

logical_or_expr     = logical_and_expr { logical_or_op logical_and_expr } ;

logical_and_expr    = equality_expr { logical_and_op equality_expr } ;

equality_expr       = relational_expr { equality_op relational_expr } ;

relational_expr     = additive_expr { relational_op additive_expr } ;

additive_expr       = multiplicative_expr { additive_op multiplicative_expr } ;

multiplicative_expr = call_expr { multiplicative_op call_expr } ;

call_expr           = arg_tuple_pipe
                    | multi_value_scope
                    | paren_value_scope
                    | unary_expr [ inline_gap call_expr ] ;  (* right associative for OSV *)
                                                  (* line-bounded: does not cross newlines *)
                                                  (* a b c parses as a (b c) on one line *)

unary_expr          = [ unary_op ] postfix_expr ;

postfix_expr        = primary_expr { postfix_suffix } ;

postfix_suffix      = index_suffix | field_access | clone_suffix | await_suffix ;
                      (* precedence: index and field > clone > await *)

index_suffix        = "[" lexeme_gap expression lexeme_gap "]" ;
                      (* the "[" must directly follow the previous expression: no space,
                         line break, or comment in between. `xs[0]` is an index; `xs [0]`
                         is `xs` followed by the list literal `[0]`. Chains with .field
                         and further indexes: grid[i][j], rec.items[0], xs[i].name.
                         container[index] is sugar for a call of the get function of the
                         container type: List -> list_get, Array -> array_get,
                         StringMap -> smap_get, IntMap -> imap_get. The get function is
                         resolved among functions only: a local, parameter, or binder of
                         the same name does not hide it.
                         The preceding expression may be a parenthesized single expression:
                         `(xs)[1]` indexes xs. An argument tuple `(a, b)[0]` is a syntax
                         error; `(xs) [1]` (with a space) is not an index. *)

field_access        = "." identifier ;
clone_suffix        = "." "clone" [ record_literal ] [ "freeze" ] ;
await_suffix        = "await" ;
                      (* reserved/planned for v0.2.0; not current v0.0.1 syntax *)

(* Primary Expressions *)
primary_expr        = literal
                    | variant_ref
                    | identifier
                    | "(" expression ")"
                    | lambda_expr
                    | block_expr
                    | match_expr
                    | then_else_expr
                    | while_expr
                    | break_expr
                    | continue_expr
                    | return_expr
                    | record_literal
                    | scope_expr ;

variant_ref         = identifier namespace_op identifier ;
                      (* in value position a payload-free variant is a value:
                         `Level::Info` is `() Level::Info`. The parser cannot
                         tell payload-free variants from the others, so the
                         type checker rejects a variant with a payload written
                         bare. As the target of a call or pipe it is the
                         constructor being applied. *)

(* Literals *)
literal             = int_literal | float_literal | string_literal
                    | char_literal | boolean_literal | unit_literal
                    | list_literal | range_literal ;

list_literal        = "[" [ expression { "," expression } ] "]" ;
range_literal       = "[" expression ".." expression "]" ;  (* closed interval Range<Int32> *)

(* Lambda Expression *)
lambda_expr         = "|" [ param_list ] "|" ( expression | block_expr ) ;
param_list          = param { "," param } ;
param               = identifier [ ":" type ] ;

(* Block Expression *)
block_expr          = "{" { statement } [ expression ] "}" ;
                      (* implicit Unit if no final expression *)

(* Conditional, Loop, and Return Expressions *)
then_else_expr      = expression lexeme_gap "then" lexeme_gap block_expr
                      lexeme_gap "else" lexeme_gap block_expr ;
while_expr          = expression lexeme_gap "while" lexeme_gap block_expr ;
break_expr          = "break" ;
continue_expr       = "continue" ;
return_expr         = ( "return" | return_label ) [ inline_gap expression ] ;
                      (* bare return followed by newline, "}", ";", or EOF returns () *)
return_label        = "return" "@" ( identifier | "match" ) ;
                      (* one token: no space around "@". Ends the innermost enclosing
                         block with that label and gives it the value. *)

(* Match Expression *)
match_expr          = expression "match" "{" match_arm { match_arm } "}" ;
match_arm           = pattern "=>" ( expression | block_expr ) ;

(* Patterns *)
pattern             = "_"                    (* wildcard *)
                    | enum_pattern          (* qualified user enum variant *)
                    | identifier             (* variable *)
                    | literal               (* literal *)
                    | record_pattern        (* record *)
                    | list_pattern ;        (* list *)

enum_pattern        = variant_ref [ "(" pattern ")" ] ;

record_pattern      = identifier "{" [ field_pattern { "," field_pattern } ] "}" ;
field_pattern       = identifier [ "=" pattern ] ;

list_pattern        = "[" [ pattern { "," pattern } ] "]"
                    | "[" pattern "|" pattern "]" ;

(* Record Literal *)
record_literal      = identifier "{" [ field_init { "," field_init } ] "}" ;
field_init          = identifier ":" expression ;

(* Scope Expression *)
scope_expr          = scope_value block_expr ;
scope_value         = identifier                      (* context name *)
                    | identifier record_literal       (* context with init *)
                    | "temporal" temporal_var         (* temporal scope *)
                    | "Arena" ;                       (* arena scope *)

(* Reserved for future extensions *)
(* macro_expr       = "macro" "!" ... ; *)
(* effect_expr      = "effect" "{" ... "}" ; *)
```

## 4. Statements

```ebnf
statement           = val_decl
                    | assignment
                    | temporal_decl
                    | expression [ ";" ] ;  (* semicolon optional; multi-line code is *)
                                           (* semicolon-free; ";" separates same-line *)
                                           (* statements or discards final block value *)
                                           (* type checker enforces purity *)

val_decl            = [ "mut" ] "val" identifier [ ":" type ] "=" expression ;
                      (* affine: each binding used at most once *)

assignment          = identifier "=" expression ;

temporal_decl       = "temporal" temporal_var [ where_clause ] ;
                      (* standalone declaration only *)
                      (* for scope use: temporal ~t { ... } *)
```

## 5. Declarations

```ebnf
(* Program Structure *)
program             = { top_decl } ;

top_decl            = function_decl
                    | record_decl
                    | enum_decl
                    | form_decl
                    | takes_decl
                    | context_decl
                    | impl_decl
                    | import_decl ;
                    (* reserved: macro_decl, type_decl *)

(* Function Declaration *)
function_decl       = { context_ann } [ "pub" ] "fun" identifier ":"
                      function_signature "=" block_expr ;

function_signature  = [ type_params ] param_block [ "->" type ] [ where_clause ] ;

type_params         = "<" type_param { "," type_param } ">" ;
type_param          = identifier [ form_bounds ] | temporal_var ;

param_block         = "(" [ param_def { "," param_def } ] ")" ;
param_def           = identifier ":" type ;

context_ann         = "@" identifier ;  (* multiple @Context on separate lines *)
                                       (* type checker handles set semantics *)

(* Record Declaration *)
record_decl         = "record" identifier [ type_params ] "{"
                      field_decl { field_decl } "}" ;

field_decl          = identifier ":" type [ "," | "\n" ] ;

(* Context Declaration *)
context_decl        = "context" identifier [ type_params ] "{"
                      field_decl { field_decl } "}" ;

(* Implementation Block *)
impl_decl           = "impl" identifier "{" method_decl { method_decl } "}" ;
method_decl         = "fun" identifier ":" function_signature "=" block_expr ;
                      (* first parameter must be self: Target; calls remain OSV *)

(* Method-only forms. A form and each form method are non-generic.
   Every method is fully typed and has no default body. *)
form_decl           = [ "pub" ] "form" identifier "{"
                      form_method_decl { form_method_decl } "}" ;

form_method_decl    = "fun" identifier ":" "("
                      "self" ":" "Self" { "," param_def } ")"
                      "->" type [ "," ] ;

(* An adoption targets a concrete, non-generic record or closed user-defined enum.
   The implementation repeats each complete signature, replacing Self with the
   target type. *)
takes_decl          = identifier "takes" identifier "{"
                      takes_method_decl { takes_method_decl } "}" ;

takes_method_decl   = "fun" identifier ":" param_block "->" type
                      "=" block_expr ;

(* Closed user enums: non-generic and non-recursive. Each variant has zero or
   one payload; function and temporal payload types are not supported. *)
enum_decl           = [ "pub" ] "enum" identifier "{"
                      variant { variant } "}" ;

variant             = identifier [ "(" type ")" ] ;

(* Import Declaration *)
dotted_path         = identifier { "." identifier } ;
import_items        = identifier
                    | "*"
                    | "{" identifier { "," identifier } "}" ;
import_decl         = "import" dotted_path [ "." import_items ] ;
```

## 6. Complete Grammar Entry Point

```ebnf
restrict_program    = program ;
```

## Notes and Design Decisions

### Operator Precedence (Highest to Lowest)
1. Postfix operations: `.field`, `.clone`, `await`
2. Unary: `!`, `-`
3. OSV call: `a b` (right associative)
4. Multiplicative: `*`, `/`, `%`
5. Additive: `+`, `-`
6. Relational: `<`, `<=`, `>`, `>=`
7. Equality: `==`, `!=`
8. Logical AND: `&&`
9. Logical OR: `||`
10. Pipe: `|>` (left associative)

### Language Philosophy
- **OSV (Object-Subject-Verb)**: Natural function composition
- **Affine Types**: Each value used at most once
- **TAT (Temporal Affine Types)**: Automatic resource cleanup
- **No Side Effects**: Expression statements must be pure
- **Simplicity**: Reduce cognitive load for developers

### Implementation Notes
- Lexer handles Unicode categories (L*, N*, etc.)
- Parser uses precedence climbing or similar for operators
- Type checker enforces affine constraints
- Code generator handles temporal cleanup

### Reserved for Future Extensions
- `macro`: Macro system
- `effect`: Effect handlers
- `type`: Type aliases

Source-level associated form types, generic forms, generic or conditional
`takes`, default form methods, and dynamic dispatch are also
reserved for future extensions.

### Edge Cases and Clarifications
- Nested comments not supported: `/* /* */ */` is invalid
- OSV precedence: `a + b c` parses as `(a + b) c`
- Line-bounded direct OSV: bare direct OSV (`a b`), scoped verb attachment, and anonymous scopes (`expr { ... }`) attach on the same line (`inline_gap`); multi-line pipelines continue explicitly via `|>`, infix operators, `.field` / `.clone`, or `then` / `else` / `match` / `while`
- Pipe stages: `|>` is the multi-line spelling of every application form — `value |> verb`, `(a, b) |> verb`, `value |> verb { ... }`, and `value |> { ... }` elaborate to the same calls as their same-line spellings
- Fallback stage: `value ?? fallback` is a pipe-level stage for `Option<T>` values; the parser expands it to `value match { Some(v) => { v } None => { fallback } }`, so the fallback is evaluated only for `None` and the result has type `T`
- Index access: `container[index]` is a postfix suffix at the level of `.field`, recognized only when the `[` directly follows the value with no space; the parser expands it to a call of a reserved callee that the type checker and code generator resolve to `list_get`, `array_get`, `smap_get`, or `imap_get` by the container type, so consumption and out-of-bounds behavior are those of the function call
- Bare variants: `Level::Info` and `Option::None` in value position are the payload-free constructor calls `() Level::Info` and `() Option::None`; both spellings are valid. A variant with a payload (`Option::Some`, `Result::Ok`, `Result::Err`, or a user variant with a payload) is still only a call or pipe target
- Postfix chain: `x.field.clone await` applies left-to-right
- Pure expressions: `x + y` (or `x + y;` when discarding the value or placing multiple statements on one line) is allowed only if type checker confirms no side effects
- Naming conventions: `UpperCamelCase` for nominal types, forms, contexts, and variant constructors; `snake_case` for functions, methods, variables, fields, modules, and lifetimes (see `docs/NAMING_AND_SYNTAX_DECISIONS.md`)

### Testing Considerations
- Complex OSV chains: `Database { temporal ~t { a |> b c } }`
- Multiple contexts: `@Database @Logger @Audit fun f: ...`
- Deep nesting: Scope expressions within match arms
- Unicode identifiers: Future consideration

## Resolved Issues (Q1-Q19)

All previous issues (Q1-Q15) resolved in v-0.6.

Additional clarifications:
- Q16: OSV vs binary precedence clarified with annotations
- Q17: temporal_decl limited to standalone declarations
- Q18: Future extensions reserved in comments
- Q19: Affine/TAT semantics noted in relevant sections
