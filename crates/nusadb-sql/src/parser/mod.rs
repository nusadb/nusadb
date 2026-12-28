//! Thin wrapper around the generic `sqlparser` crate (a Rust SQL tokenizer +
//! AST library, *not* tied to any specific database product), with conversion
//! to NusaDB's own internal AST.
//!
//! **Do not** import `sqlparser` types anywhere outside this module — they are
//! wrapped in our [`ast`] at the door. Downstream layers (analyzer,
//! planner, executor) must never see a `sqlparser` type; this is the
//! anti-corruption layer that lets the dependency be upgraded in one place.
//!
//! The parser accepts exactly one statement per [`parse`] call. Tokenising and
//! grammar use sqlparser's `GenericDialect`, which is the only way to enable the
//! grammar extensions NusaDB models — e.g. `UPDATE … FROM`, gated inside
//! sqlparser on a dialect **type** whitelist (`dialect_of!`), so a custom
//! `Dialect` cannot opt in. `GenericDialect`'s tokenizer is more permissive than
//! NusaDB's documented surface, so `reject_widened_lexicon` re-narrows the
//! identifier lexicon to exactly what [`NusaDialect`] defines (the
//! tokenize-time gate the surface promises), and the converters reject every
//! grammar construct outside the surface. Valid SQL outside NusaDB's current
//! surface is rejected with [`Error::Unsupported`].
//!
//! The converters are organised into per-concern submodules (ADR 007): `ddl`, `dml`,
//! `query`, `select`, `expr`. They form one tightly-connected web of free functions, so
//! each resolves its siblings through a glob re-export rather than a long explicit import list.
#![allow(clippy::wildcard_imports)]

use core::any::TypeId;
use sqlparser::ast as sql;
use sqlparser::dialect::{Dialect, GenericDialect, Precedence};
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use nusadb_core::ColumnType;

use crate::ast;
use crate::error::Error;

mod column_words;
mod comments;
pub use comments::{skip_leading_comments, split_statements};
mod dcl;
mod ddl;
mod dml;
mod exclusion;
mod expr;
mod fk_set_columns;
mod index_name;
mod query;
mod script;
mod select;
mod set_constraints;
mod unique_index;
use ddl::*;
use dml::*;
use expr::*;
use query::*;
pub(crate) use script::{
    RaiseLevel, RaiseOption, RaiseSpec, RaiseText, ScriptBlock, ScriptStmt, TriggerReturn,
    is_script, parse_script, parse_script_once, returns_trigger_row,
};
use select::*;

/// NusaDB's SQL dialect — the documented identifier surface.
///
/// Unquoted identifiers are case-insensitive (folded to lowercase) and consist of ASCII
/// letters/digits/`_` with `$` allowed as a non-leading character; `"..."` quotes an identifier and
/// `'...'` a string literal.
///
/// Tokenising actually runs on `GenericDialect` (the only way to reach the
/// grammar extensions NusaDB models — see the module docs), whose identifier
/// lexicon is wider (it admits `@`/`#`-led and non-ASCII identifiers). So
/// `NusaDialect` is **not** handed to the tokenizer; instead it is the single
/// source of truth for the identifier surface that `reject_widened_lexicon`
/// consults to reject any token outside it. Case-folding is applied separately
/// by `fold_ident`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NusaDialect;

impl Dialect for NusaDialect {
    fn is_identifier_start(&self, ch: char) -> bool {
        ch.is_ascii_alphabetic() || ch == '_'
    }

    fn is_identifier_part(&self, ch: char) -> bool {
        ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
    }
}

/// The dialect passed to the sqlparser tokenizer/parser at runtime.
///
/// Several grammar extensions (e.g. `UPDATE … FROM`, `AGG … FILTER (WHERE …)`) are
/// gated on a `dialect_of!` type-ID whitelist inside sqlparser — the only way to opt in
/// is to make the dialect's [`Dialect::dialect`] return a recognised [`TypeId`]. This
/// struct delegates `dialect()` to [`GenericDialect`]'s `TypeId` (which is in every
/// such whitelist), while adding the capabilities that `GenericDialect` alone does not
/// enable (notably `FILTER` during aggregation).
#[derive(Debug, Default, Clone, Copy)]
struct NusaParserDialect;

impl Dialect for NusaParserDialect {
    fn dialect(&self) -> TypeId {
        // Report as GenericDialect so sqlparser's dialect_of! whitelists pass.
        TypeId::of::<GenericDialect>()
    }

    fn is_identifier_start(&self, ch: char) -> bool {
        // GenericDialect allows Unicode; NusaDB's documented surface is ASCII-only.
        // NusaDialect enforces that after the parse via `reject_widened_lexicon`.
        ch.is_alphabetic() || ch == '_'
    }

    fn is_identifier_part(&self, ch: char) -> bool {
        ch.is_alphabetic() || ch.is_ascii_digit() || ch == '_' || ch == '$'
    }

    fn supports_filter_during_aggregation(&self) -> bool {
        true
    }

    fn supports_group_by_expr(&self) -> bool {
        true // enables ROLLUP/CUBE/GROUPING SETS as GROUP BY expressions
    }

    fn supports_create_table_like_parenthesized(&self) -> bool {
        // `CREATE TABLE t2 (LIKE src)` (the SQL-standard form) — the converter copies src's columns.
        // Without this the `(LIKE src)` is parsed as a `like` column of type `src`.
        true
    }

    fn supports_explain_with_utility_options(&self) -> bool {
        // `EXPLAIN (FORMAT JSON, ANALYZE, VERBOSE) ...` — the parenthesized option list. Without this
        // only the bare `EXPLAIN FORMAT JSON` spelling parses; the converter folds the option list
        // into the same `ExplainOptions`.
        true
    }

    fn supports_insert_table_alias(&self) -> bool {
        true
    }

    fn supports_select_wildcard_except(&self) -> bool {
        // Must be true (same as GenericDialect) so that `SELECT * EXCEPT (col)`
        // is tokenised as a wildcard decoration that our converter can reject with
        // `Unsupported` rather than falling through to a misleading `Syntax` error
        // (sqlparser would parse `EXCEPT` as a set-operation keyword otherwise).
        true
    }

    fn supports_array_typedef_with_brackets(&self) -> bool {
        // `INT[]` / `TEXT[]` column + cast types (arrays). 0.51's GenericDialect parsed the
        // bracket suffix unconditionally; 0.62 gates it behind this hook.
        true
    }

    fn supports_bitwise_shift_operators(&self) -> bool {
        // `<<` / `>>` integer shifts. Same story: newly gated in 0.62.
        true
    }

    fn supports_string_escape_constant(&self) -> bool {
        // `E'…'` escape-string literals: the 0.51 tokenizer
        // recognized the prefix unconditionally; 0.62 gates it behind this hook, and the
        // migration dropped it — `E'a\tb'` tokenized as identifier `E` + a plain string. The
        // tokenizer interprets the backslash escapes, so the literal reaches the converter
        // already unescaped.
        true
    }

    fn supports_unicode_string_literal(&self) -> bool {
        // `U&'…'` unicode-string literals (`\XXXX` code points), same regression class.
        true
    }

    fn supports_select_wildcard_exclude(&self) -> bool {
        // Like `supports_select_wildcard_except` above: keep `SELECT * EXCLUDE (a)` parsing as a
        // wildcard decoration so our converter rejects it loudly with `Unsupported` instead of a
        // misleading `Syntax` error.
        true
    }

    fn supports_select_wildcard_replace(&self) -> bool {
        // Same rationale for `SELECT * REPLACE (expr AS col)`.
        true
    }

    fn parse_prefix(
        &self,
        parser: &mut Parser,
    ) -> Option<Result<sql::Expr, sqlparser::parser::ParserError>> {
        // Prefix `@@` — the geometric center operator. sqlparser parses the geometric *prefix*
        // operators only behind `supports_geometric_types()`, which would also change how the many
        // infix geometric/range operators this wrapper hooks itself get tokenized. So recognize just
        // this one prefix form here. A `@@` in infix position (the full-text match) is untouched —
        // this fires only when `@@` starts an expression.
        // Prefix `!!` — the tsquery negation operator. sqlparser's default prefix parser maps the
        // `!!` token to a prefix factorial only under one specific built-in dialect (a `dialect_of!`
        // check this wrapper does not satisfy), so `!!` would otherwise fail to parse; recognize it
        // here as a prefix operator (there is no numeric prefix factorial in NusaDB's surface, so the
        // spelling is unambiguous). A `@@` in infix position (the full-text match) is untouched — the
        // hooks fire only in prefix position.
        // Prefix `|/` (square root) and `||/` (cube root) — sqlparser gates them behind the
        // reference dialect's type-id, so recognize them here. Their operand binds at the
        // "any other operator" level: LOOSER than arithmetic (`|/ 25 + 11` roots 36) but TIGHTER
        // than comparison (`|/ 25 = 5` compares the root) — a raw level between Eq (20) and
        // PlusMinus (30), which no named [`Precedence`] variant provides.
        const PREFIX_ROOT_PREC: u8 = 21;
        let (op, prec) = match parser.peek_token().token {
            Token::AtAt => (
                sql::UnaryOperator::DoubleAt,
                self.prec_value(Precedence::PlusMinus),
            ),
            Token::DoubleExclamationMark => (
                sql::UnaryOperator::PGPrefixFactorial,
                self.prec_value(Precedence::PlusMinus),
            ),
            Token::PGSquareRoot => (sql::UnaryOperator::PGSquareRoot, PREFIX_ROOT_PREC),
            Token::PGCubeRoot => (sql::UnaryOperator::PGCubeRoot, PREFIX_ROOT_PREC),
            _ => return None,
        };
        parser.next_token();
        Some(parser.parse_subexpr(prec).map(|expr| sql::Expr::UnaryOp {
            op,
            expr: Box::new(expr),
        }))
    }

    fn parse_infix(
        &self,
        parser: &mut Parser,
        expr: &sql::Expr,
        precedence: u8,
    ) -> Option<Result<sql::Expr, sqlparser::parser::ParserError>> {
        if let Some(parsed) = parse_is_distinct_from(parser, expr, self.prec_value(Precedence::Is))
        {
            return Some(parsed);
        }
        // Vector distance operators `<->` (L2), `<#>` (negative inner product) and `<+>` (L1).
        // With geometric types off (the surface this wrapper reports), the tokenizer never fuses
        // these into single tokens: it emits `<` then `->`/`#>` (Arrow/HashArrow), or `<` `+` `>`.
        // Recognize those *adjacent* sequences here — a plain `a < b` (Lt not followed by an
        // adjacent Arrow/HashArrow/`+ >`) and `x<-5` (Lt then Minus) fall through untouched, so no
        // existing comparison changes meaning. Emitting a `Custom` operator lets the converter map
        // each to its distance op.
        if let Some((symbol, tokens)) = recognize_vector_distance_op(parser) {
            return Some(emit_custom_infix(parser, expr, precedence, symbol, tokens));
        }
        // Geometric predicate operators `?||` (parallel), `?-|` (perpendicular) and `?#`
        // (intersects). Like the JSON key-existence operators below they begin with the `?`
        // (`Placeholder("?")`) token, so they must be recognized *before* it — otherwise the JSON
        // hook would consume the lone `?` and mis-parse the tail. The fused forms are distinct token
        // sequences (`?||` = `Placeholder` + `StringConcat`, `?-|` = `Placeholder` + `Minus` + `Pipe`,
        // `?#` = `Placeholder` + `Sharp`), all requiring direct adjacency, so JSON `?` / `?|` / `?&`
        // (whose second token is a lone `Pipe`/`Ampersand`, never `StringConcat`) fall through here
        // untouched.
        if let Some((symbol, tokens)) = recognize_geom_predicate(parser) {
            return Some(emit_custom_infix(parser, expr, precedence, symbol, tokens));
        }
        // JSON key-existence operators `?` / `?|` / `?&`. The tokenizer only fuses these into
        // `Question`/`QuestionPipe`/`QuestionAnd` for a dialect that enables geometric types —
        // which this one deliberately does not, because that also fuses `<->` and would break the
        // vector distance operator above. With them off, `?` arrives as `Placeholder("?")` (a
        // spelling `convert_placeholder` refuses: NusaDB's placeholders are `$1`, `$2`, …), so
        // recognizing it here as an infix operator takes nothing away.
        if let Some((symbol, tokens)) = recognize_json_exists_op(parser) {
            return Some(emit_custom_infix(parser, expr, precedence, symbol, tokens));
        }
        // Geometric same-as `~=`. The tokenizer emits `~` (`Tilde`) then an adjacent `=` (`Eq`);
        // recognize that pair here and emit a `Custom("~=")` operator the converter maps to the
        // geometric same-as. A bare `~` (regex match) or a spaced `~ =` falls through untouched.
        if let Some((symbol, tokens)) = recognize_geom_same_as(parser) {
            return Some(emit_custom_infix(parser, expr, precedence, symbol, tokens));
        }
        // INET subnet-or-equal `<<=` / supernet-or-equal `>>=`. The tokenizer emits `<<` / `>>`
        // (`ShiftLeft` / `ShiftRight`) followed by an adjacent `=` (`Eq`); recognize that pair here
        // and emit a `Custom("<<=")` / `Custom(">>=")` the converter maps to the network predicate.
        // A bare `<<` / `>>` (integer bit shift or the INET strict subnet/supernet predicate) and a
        // spaced `<< =` fall through untouched.
        if let Some((symbol, tokens)) = recognize_inet_subnet_eq(parser) {
            return Some(emit_custom_infix(parser, expr, precedence, symbol, tokens));
        }
        // Range adjacency `-|-`. The tokenizer emits `-` (`Minus`), a directly-adjacent `|` (`Pipe`),
        // then a directly-adjacent `-` (`Minus`); recognize that triple here and emit a `Custom("-|-")`
        // the converter maps to the range adjacency operator. A bare `-` (subtraction), a spaced
        // `- | -`, and `a -| b` (only two of the three) fall through untouched.
        if let Some((symbol, tokens)) = recognize_range_adjacent(parser) {
            return Some(emit_custom_infix(parser, expr, precedence, symbol, tokens));
        }
        // Range not-extend `&<` (does not extend to the right of) / `&>` (does not extend to the left
        // of). The tokenizer emits `&` (`Ampersand`) then a directly-adjacent `<` (`Lt`) / `>` (`Gt`);
        // recognize that pair here and emit a `Custom("&<")` / `Custom("&>")` the converter maps to the
        // range predicate. Array overlap `&&` tokenizes as a single `Overlap` (never two `Ampersand`s),
        // so it is untouched, as are a bare `&` (integer/bit/INET AND) and a spaced `& <`.
        if let Some((symbol, tokens)) = recognize_range_not_extend(parser) {
            return Some(emit_custom_infix(parser, expr, precedence, symbol, tokens));
        }
        // `#` — the reference engine's integer XOR. sqlparser's own infix table gates the Sharp
        // token behind a dialect TypeId this wrapper does not report (it must keep reporting
        // `GenericDialect`'s — see `dialect()`), so parse the operator here. The default precedence table
        // already assigns `#` the caret tier for every dialect, so the Pratt loop reaches this
        // hook; any other token falls through untouched.
        if parser.peek_token().token != Token::Sharp {
            return None;
        }
        let _sharp = parser.next_token();
        Some(
            parser
                .parse_subexpr(precedence)
                .map(|right| sql::Expr::BinaryOp {
                    left: Box::new(expr.clone()),
                    op: sql::BinaryOperator::PGBitwiseXor,
                    right: Box::new(right),
                }),
        )
    }

    fn get_next_precedence(
        &self,
        parser: &Parser,
    ) -> Option<Result<u8, sqlparser::parser::ParserError>> {
        // The JSON operators — navigation `->` `->>` `#>` `#>>` and containment `@>` `<@` — bind
        // tighter than every comparison, so `j ->> 'k' = 'v'` is `(j ->> 'k') = 'v'` and
        // `j ->> 'k' IS NULL` is `(j ->> 'k') IS NULL`. sqlparser's default table puts them below
        // `IS`/`=`/`LIKE` (16 vs 17/20/19), which would parse those as `j ->> ('k' = 'v')` and
        // type-error. Give them a precedence above comparison but below the arithmetic `+`/`-`
        // (default `PlusMinus` = 30) — matching where the standard operator class sits — so the
        // common `col ->> 'k' = 'v'` / `IS NULL` idioms parse correctly. Every other token falls
        // through to the default table (`None`).
        //
        // The key-existence operators `?` / `?|` / `?&` join that class: they arrive as a
        // `Placeholder` token (see `recognize_json_exists_op`), for which the default table has no
        // precedence at all, so without this the Pratt loop would stop before `parse_infix` ever
        // sees them.
        match parser.peek_token().token {
            Token::Arrow
            | Token::LongArrow
            | Token::HashArrow
            | Token::HashLongArrow
            | Token::HashMinus
            | Token::AtArrow
            | Token::ArrowAt => Some(Ok(25)),
            Token::Placeholder(ref p) if p == "?" => Some(Ok(25)),
            // Geometric same-as `~=` — the `~` (`Tilde`) followed by an adjacent `=` sits at the
            // comparison tier so `a ~= b` binds like an equality. A bare `~` keeps its default
            // precedence (fall through to `None`).
            Token::Tilde if recognize_geom_same_as(parser).is_some() => Some(Ok(25)),
            // INET subnet-or-equal `<<=` / supernet-or-equal `>>=` — the `<<` / `>>` token followed
            // by an adjacent `=` sits at the comparison tier so `a <<= b` binds like an equality. A
            // bare `<<` / `>>` keeps its default precedence (fall through to `None`).
            Token::ShiftLeft | Token::ShiftRight if recognize_inet_subnet_eq(parser).is_some() => {
                Some(Ok(25))
            },
            // Range adjacency `-|-` — the `-` `|` `-` triple sits at the comparison tier so
            // `a -|- b` binds like an equality. A bare `-` keeps its default `PlusMinus` precedence
            // (fall through to `None`) so ordinary subtraction is unaffected.
            Token::Minus if recognize_range_adjacent(parser).is_some() => Some(Ok(25)),
            // Range not-extend `&<` / `&>` — the `&` `<` / `&` `>` pair sits at the comparison tier so
            // `a &< b` binds like an equality. A bare `&` keeps its default precedence (fall through
            // to `None`).
            Token::Ampersand if recognize_range_not_extend(parser).is_some() => Some(Ok(25)),
            _ => None,
        }
    }
}

/// Consume `tokens` tokens for a recognized fused operator and build the infix `Custom(symbol)`
/// application over `expr` and the right operand parsed at `precedence`. Shared by every
/// `recognize_*` hook in [`NusaParserDialect::parse_infix`], which differ only in the symbol and the
/// token count they detect.
fn emit_custom_infix(
    parser: &mut Parser,
    expr: &sql::Expr,
    precedence: u8,
    symbol: &str,
    tokens: usize,
) -> Result<sql::Expr, sqlparser::parser::ParserError> {
    for _ in 0..tokens {
        parser.next_token();
    }
    parser
        .parse_subexpr(precedence)
        .map(|right| sql::Expr::BinaryOp {
            left: Box::new(expr.clone()),
            op: sql::BinaryOperator::Custom(symbol.to_owned()),
            right: Box::new(right),
        })
}

/// Recognize the INET subnet-or-equal `<<=` / supernet-or-equal `>>=` operators at the current
/// parser position, where the next token is a `<<` (`Token::ShiftLeft`) or `>>` (`Token::ShiftRight`).
/// Returns the canonical symbol and the number of tokens it spans, or `None` when the token after the
/// shift is not a directly-adjacent `=` (so a bare `<<` / `>>` — an integer bit shift or the INET
/// strict subnet/supernet predicate — and a spaced `<< =` are left untouched).
fn recognize_inet_subnet_eq(parser: &Parser) -> Option<(&'static str, usize)> {
    let shift = parser.peek_token_ref();
    let symbol = match shift.token {
        Token::ShiftLeft => "<<=",
        Token::ShiftRight => ">>=",
        _ => return None,
    };
    let after = parser.peek_nth_token_ref(1);
    (matches!(after.token, Token::Eq) && shift.span.end == after.span.start).then_some((symbol, 2))
}

/// Recognize the geometric same-as operator `~=` at the current parser position, where the next
/// token is a `~` (`Token::Tilde`). Returns the canonical symbol and the number of tokens it spans,
/// or `None` when the token after `~` is not a directly-adjacent `=` (so a bare `~` regex match or a
/// spaced `~ =` is left untouched).
fn recognize_geom_same_as(parser: &Parser) -> Option<(&'static str, usize)> {
    let tilde = parser.peek_token_ref();
    if tilde.token != Token::Tilde {
        return None;
    }
    let after = parser.peek_nth_token_ref(1);
    (matches!(after.token, Token::Eq) && tilde.span.end == after.span.start).then_some(("~=", 2))
}

/// Recognize a geometric predicate operator (`?||` parallel, `?-|` perpendicular, `?#` intersects)
/// at the current parser position, where the next token is a `?` (`Placeholder("?")`). Returns the
/// canonical symbol and the number of tokens it spans, or `None` when the tokens after `?` are not
/// one of these fused forms (so the plain JSON `?` / `?|` / `?&` key-existence operators, and a
/// spaced `? …`, are left for [`recognize_json_exists_op`]).
///
/// With geometric types disabled — the surface [`NusaParserDialect`] reports — the tokenizer emits
/// `?||` as `Placeholder("?")` + `StringConcat` (the whole `||` fuses into one token), `?-|` as
/// `Placeholder("?")` + `Minus` + `Pipe`, and `?#` as `Placeholder("?")` + `Sharp`. Each piece must
/// be directly adjacent (compared via token spans), so a spaced `j ? || x` keeps its tokens separate
/// and the JSON `?|` (a lone `Pipe`, never `StringConcat`) is never mistaken for `?||`.
fn recognize_geom_predicate(parser: &Parser) -> Option<(&'static str, usize)> {
    let question = parser.peek_token_ref();
    match question.token {
        Token::Placeholder(ref p) if p == "?" => {},
        _ => return None,
    }
    let after = parser.peek_nth_token_ref(1);
    if question.span.end != after.span.start {
        return None;
    }
    match after.token {
        // `?||` — `||` tokenizes as a single `StringConcat`.
        Token::StringConcat => Some(("?||", 2)),
        // `?#` — `#` is a `Sharp`.
        Token::Sharp => Some(("?#", 2)),
        // `?-|` — a `Minus` then a directly-adjacent `Pipe`.
        Token::Minus => {
            let pipe = parser.peek_nth_token_ref(2);
            (matches!(pipe.token, Token::Pipe) && after.span.end == pipe.span.start)
                .then_some(("?-|", 3))
        },
        _ => None,
    }
}

/// Recognize the range adjacency operator `-|-` at the current parser position, where the next token
/// is a `-` (`Token::Minus`). Returns the canonical symbol and the number of tokens it spans, or
/// `None` when the tokens after it are not a directly-adjacent `|` (`Token::Pipe`) then `-`
/// (`Token::Minus`) — so a bare `-` (subtraction), a spaced `- | -`, and `a -| b` are left untouched.
fn recognize_range_adjacent(parser: &Parser) -> Option<(&'static str, usize)> {
    let minus = parser.peek_token_ref();
    if minus.token != Token::Minus {
        return None;
    }
    let pipe = parser.peek_nth_token_ref(1);
    if !matches!(pipe.token, Token::Pipe) || minus.span.end != pipe.span.start {
        return None;
    }
    let minus2 = parser.peek_nth_token_ref(2);
    (matches!(minus2.token, Token::Minus) && pipe.span.end == minus2.span.start)
        .then_some(("-|-", 3))
}

/// Recognize the range not-extend operators `&<` (does not extend to the right of) / `&>` (does not
/// extend to the left of) at the current parser position, where the next token is a `&`
/// (`Token::Ampersand`). Returns the canonical symbol and the number of tokens it spans, or `None`
/// when the token after `&` is not a directly-adjacent `<` (`Token::Lt`) / `>` (`Token::Gt`) — so a
/// bare `&` (integer/bit/INET AND), the array-overlap `&&` (a single `Token::Overlap`), and a spaced
/// `& <` are left untouched.
fn recognize_range_not_extend(parser: &Parser) -> Option<(&'static str, usize)> {
    let amp = parser.peek_token_ref();
    if amp.token != Token::Ampersand {
        return None;
    }
    let after = parser.peek_nth_token_ref(1);
    if amp.span.end != after.span.start {
        return None;
    }
    match after.token {
        Token::Lt => Some(("&<", 2)),
        Token::Gt => Some(("&>", 2)),
        _ => None,
    }
}

/// Recognize a JSON key-existence operator (`?`, `?|`, `?&`) at the current parser position.
/// Returns the operator's canonical symbol and the number of tokens it spans, or `None` when the
/// next token is not one.
///
/// With geometric types disabled — the surface [`NusaParserDialect`] reports — the tokenizer emits
/// `?` as `Placeholder("?")` and does not fuse the two-character forms, so `?|` arrives as
/// `Placeholder("?")` + `Pipe` and `?&` as `Placeholder("?")` + `Ampersand`. The second token only
/// joins when it is directly adjacent (compared via token spans), so a spaced `j ? | x` keeps its
/// tokens separate exactly as the reference engine's lexer would.
fn recognize_json_exists_op(parser: &Parser) -> Option<(&'static str, usize)> {
    let question = parser.peek_token_ref();
    match question.token {
        Token::Placeholder(ref p) if p == "?" => {},
        _ => return None,
    }
    let after = parser.peek_nth_token_ref(1);
    if question.span.end != after.span.start {
        return Some(("?", 1));
    }
    match after.token {
        Token::Pipe => Some(("?|", 2)),
        Token::Ampersand => Some(("?&", 2)),
        _ => Some(("?", 1)),
    }
}

/// `IS [NOT] DISTINCT FROM` at the parser's position, bound like the other `IS` tests: its right
/// operand stops at a looser operator, so `a IS DISTINCT FROM b OR c` is
/// `(a IS DISTINCT FROM b) OR c`. The generic parser reads the right operand as a whole
/// expression, swallowing the `OR`. `None` when the next tokens are not this test.
fn parse_is_distinct_from(
    parser: &mut Parser,
    expr: &sql::Expr,
    is_precedence: u8,
) -> Option<Result<sql::Expr, sqlparser::parser::ParserError>> {
    if !matches!(&parser.peek_nth_token_ref(0).token, sqlparser::tokenizer::Token::Word(w) if w.keyword == Keyword::IS)
    {
        return None;
    }
    let negated = match (
        &parser.peek_nth_token_ref(1).token,
        &parser.peek_nth_token_ref(2).token,
    ) {
        (sqlparser::tokenizer::Token::Word(a), _) if a.keyword == Keyword::DISTINCT => false,
        (sqlparser::tokenizer::Token::Word(a), sqlparser::tokenizer::Token::Word(b))
            if a.keyword == Keyword::NOT && b.keyword == Keyword::DISTINCT =>
        {
            true
        },
        _ => return None,
    };
    let keywords: &[Keyword] = if negated {
        &[Keyword::IS, Keyword::NOT, Keyword::DISTINCT, Keyword::FROM]
    } else {
        &[Keyword::IS, Keyword::DISTINCT, Keyword::FROM]
    };
    if !parser.parse_keywords(keywords) {
        return None;
    }
    let right = match parser.parse_subexpr(is_precedence) {
        Ok(right) => Box::new(right),
        Err(e) => return Some(Err(e)),
    };
    let left = Box::new(expr.clone());
    Some(Ok(if negated {
        sql::Expr::IsNotDistinctFrom(left, right)
    } else {
        sql::Expr::IsDistinctFrom(left, right)
    }))
}

/// Recognize a vector distance operator at the current parser position, where the next token is a
/// `<` (`Token::Lt`). Returns the operator's canonical symbol and the number of tokens it spans, or
/// `None` when the tokens after `<` are not a fused distance operator.
///
/// With geometric types disabled — the surface [`NusaParserDialect`] reports — the tokenizer emits
/// each of these as several tokens rather than one: `<->` is `<` + `->` (`Arrow`), `<#>` is `<` +
/// `#>` (`HashArrow`), and `<+>` is `<` + `+` + `>`. A distance operator is only matched when the
/// pieces are directly adjacent (no whitespace, compared via token spans), so a spaced comparison
/// like `a < ->b` or `a < +b` — and `x<-5` (`<` then `-`) — never matches and keeps its meaning.
fn recognize_vector_distance_op(parser: &Parser) -> Option<(&'static str, usize)> {
    fn adjacent(left: &TokenWithSpan, right: &TokenWithSpan) -> bool {
        left.span.end == right.span.start
    }
    let lt = parser.peek_token_ref();
    if lt.token != Token::Lt {
        return None;
    }
    let after = parser.peek_nth_token_ref(1);
    if !adjacent(lt, after) {
        return None;
    }
    match after.token {
        Token::Arrow => Some(("<->", 2)),
        Token::HashArrow => Some(("<#>", 2)),
        Token::Plus => {
            let gt = parser.peek_nth_token_ref(2);
            (matches!(gt.token, Token::Gt) && adjacent(after, gt)).then_some(("<+>", 3))
        },
        _ => None,
    }
}

/// Parse a single SQL statement into the internal [`ast::Statement`].
///
/// Accepts the [`NusaDialect`] surface; the underlying tokenizer uses
/// `GenericDialect` to enable grammar extensions inside sqlparser. The input
/// must contain exactly one statement; empty input and multi-statement input
/// are both rejected.
pub fn parse(sql: &str) -> Result<ast::Statement, Error> {
    crate::stack::with_statement_stack(|| parse_statement(sql))
}

/// [`parse`], on the statement's stack.
#[allow(
    clippy::too_many_lines,
    reason = "a flat chain of statement recognizers; length tracks the number of statement forms               custom-parsed, not branching depth"
)]
fn parse_statement(sql: &str) -> Result<ast::Statement, Error> {
    // This parse's `EXCLUDE` rewrites, and only they, may produce an exclusion constraint.
    let _exclusion_scope = exclusion::RewriteScope::enter(true);
    // A comment before, after or inside the statement must not change which statement it is: the
    // recognizers below read its first and last words.
    let blanked = comments::blank_comments(sql);
    let sql: &str = &blanked;
    // Re-narrow the identifier lexicon to NusaDB's surface before anything else, so the gate
    // covers every path (the VACUUM / COMMENT recognizers below as well as the generic parser).
    reject_widened_lexicon(sql)?;
    // Refuse a statement nested deeper than the parser accepts BEFORE the generic parser (or any
    // recognizer below) builds an AST from it: a very deeply nested expression would otherwise
    // overflow the stack when the tree is analyzed, evaluated, or dropped, aborting the whole
    // process. This is a flat token scan, so it cannot itself recurse.
    reject_excessive_nesting(sql)?;
    // `VACUUM` (and `EXPLAIN VACUUM`) is read here in full: the generic grammar's `VACUUM` is
    // another dialect's.
    if let Some(result) = recognize_vacuum(sql) {
        return result;
    }
    // `REINDEX ...` is likewise not modelled as a statement by the generic tokenizer; recognize it
    // here and accept it as a no-op (see `recognize_reindex`).
    if let Some(stmt) = recognize_reindex(sql) {
        return Ok(stmt);
    }
    if let Some(stmt) = recognize_cluster(sql) {
        return Ok(stmt);
    }
    // `CHECKPOINT` is not modelled by the generic tokenizer either; recognize the bare form here.
    if let Some(stmt) = recognize_checkpoint(sql) {
        return Ok(stmt);
    }
    // `ABORT [WORK | TRANSACTION] [AND [NO] CHAIN]` is `ROLLBACK` spelled another way.
    if let Some(rest) = abort_tail(sql) {
        return parse_statement(&format!("ROLLBACK{rest}"));
    }
    // `PREPARE TRANSACTION 'gid'`, `COMMIT PREPARED 'gid'`, `ROLLBACK PREPARED 'gid'`: two-phase
    // commit; the generic grammar reads the first as a prepared statement and refuses the others.
    if let Some(result) = recognize_two_phase(sql) {
        return result;
    }
    // `COMMENT ON ...` is tokenized by `sqlparser` 0.51 but not modelled as a statement, so
    // (like `VACUUM`) recognize and parse it ourselves before the generic path.
    if let Some(result) = recognize_comment(sql) {
        return result;
    }
    // `SET CONSTRAINTS ...` and `ALTER TABLE ... ALTER CONSTRAINT ...`: no generic grammar.
    if let Some(result) = set_constraints::recognize_set_constraints(sql) {
        return result;
    }
    if let Some(result) = set_constraints::recognize_alter_constraint(sql) {
        return result;
    }
    // Access control. `SET ROLE` / `RESET ROLE` must be recognized before the generic `SET`/`RESET`
    // handling below, which would otherwise file `role` away as an ordinary session variable and
    // report success while the session's privileges stayed exactly as they were.
    if let Some(result) = dcl::recognize_set_role(sql) {
        return result;
    }
    if let Some(result) = dcl::recognize_grant(sql) {
        return result;
    }
    if let Some(result) = dcl::recognize_revoke(sql) {
        return result;
    }
    if let Some(result) = dcl::recognize_create_role(sql) {
        return result;
    }
    if let Some(result) = dcl::recognize_drop_role(sql) {
        return result;
    }
    if let Some(result) = dcl::recognize_alter_role(sql) {
        return result;
    }
    if let Some(result) = recognize_alter_owner(sql) {
        return result;
    }
    // `RESET name` is not in the generic tokenizer's statement grammar; recognize it
    // ourselves and model it as a `SetVariable` with no value (reset to default).
    if let Some(result) = recognize_reset(sql) {
        return result;
    }
    // `COPY ... FROM STDIN` makes `sqlparser` 0.51 expect an inline data block (terminated by a
    // `\.` line); over the wire the rows arrive separately, so we drive the parser ourselves
    // rather than feed it a statement it would reject at EOF.
    if let Some(result) = recognize_copy(sql) {
        return result;
    }
    // `REFRESH MATERIALIZED VIEW name` — sqlparser has no REFRESH keyword, so recognize it here.
    if let Some(result) = recognize_refresh(sql) {
        return result;
    }
    // `DROP MATERIALIZED VIEW name` — sqlparser 0.51 rejects the MATERIALIZED keyword after DROP, so
    // recognize it ourselves (plain `DROP VIEW` still goes through the generic parser).
    if let Some(result) = recognize_rename_matview(sql) {
        return result;
    }
    // `ALTER VIEW | SEQUENCE | INDEX ... RENAME TO`: the generic grammar reads `ALTER VIEW` as a
    // redefinition and has no `ALTER SEQUENCE`; any other action of these statements falls through.
    if let Some(result) = recognize_rename_relation(sql) {
        return result;
    }
    // `ALTER VIEW ... SET (...) | RESET (...)`: the generic grammar has no view options.
    if let Some(result) = recognize_alter_view_options(sql) {
        return result;
    }
    if let Some(result) = recognize_drop_matview(sql) {
        return result;
    }
    // `DROP DATABASE [IF EXISTS] name` — sqlparser 0.51 has no DATABASE drop grammar; recognize the
    // single-database compatibility no-op ourselves (CREATE DATABASE goes through the generic parser).
    if let Some(result) = recognize_drop_database(sql) {
        return result;
    }
    // `ALTER DATABASE name ...` — single-database compatibility no-op (sqlparser's grammar is narrow).
    if let Some(result) = recognize_alter_database(sql) {
        return result;
    }
    // `CREATE POLICY ...` / `DROP POLICY ...` — sqlparser 0.51 has no RLS-policy grammar, so
    // drive its primitives ourselves.
    if let Some(result) = recognize_create_policy(sql) {
        return result;
    }
    if let Some(result) = recognize_drop_policy(sql) {
        return result;
    }
    if let Some(result) = recognize_alter_policy(sql) {
        return result;
    }
    // `CREATE [OR REPLACE] TRIGGER ...` / `DROP TRIGGER ...` — sqlparser 0.51 only
    // models the `EXECUTE FUNCTION` trigger form, but NusaDB triggers run a SQL statement body, so
    // drive the grammar ourselves.
    if let Some(result) = recognize_create_trigger(sql) {
        return result;
    }
    if let Some(result) = recognize_drop_trigger(sql) {
        return result;
    }
    if let Some(result) = recognize_alter_trigger(sql) {
        return result;
    }
    // `CREATE TYPE name AS ENUM (...)` / `DROP TYPE ...`: sqlparser 0.51 only models the
    // composite `CREATE TYPE name AS (...)` form and has no `DROP TYPE`, so drive these ourselves.
    if let Some(result) = recognize_create_type_enum(sql) {
        return result;
    }
    if let Some(result) = recognize_drop_type(sql) {
        return result;
    }
    // `CREATE DOMAIN ...` / `DROP DOMAIN ...` — sqlparser's grammar for these is narrow, so drive
    // them ourselves (the base type + constraints).
    if let Some(result) = recognize_create_domain(sql) {
        return result;
    }
    if let Some(result) = recognize_drop_domain(sql) {
        return result;
    }
    // `CREATE [OR REPLACE] PROCEDURE ...` / `DROP PROCEDURE ...` / `CALL ...` —
    // drive these ourselves so the procedure body (a `$$…$$` / `'…'` SQL block) is captured verbatim.
    if let Some(result) = recognize_create_procedure(sql) {
        return result;
    }
    if let Some(result) = recognize_drop_procedure(sql) {
        return result;
    }
    if let Some(result) = recognize_call(sql) {
        return result;
    }
    // `CREATE [OR REPLACE] FUNCTION ...` / `DROP FUNCTION ...`: a SQL scalar function whose
    // `SELECT` body is captured verbatim.
    if let Some(result) = recognize_create_function(sql) {
        return result;
    }
    if let Some(result) = recognize_drop_function(sql) {
        return result;
    }
    // `DO [LANGUAGE ...] $$ body $$` — an anonymous code block, run once with no parameters.
    if let Some(result) = recognize_do(sql) {
        return result;
    }
    // `LOCK TABLE t IN <mode> MODE` — the `IN <mode> MODE` form; sqlparser only models the
    // `LOCK TABLES … READ|WRITE` form, so recognize this syntax here.
    if let Some(result) = recognize_lock_table(sql) {
        return result;
    }
    // `LISTEN channel` / `UNLISTEN channel|*` / `NOTIFY channel [, 'payload']` (async pub/sub) —
    // sqlparser 0.51 has no grammar for any of these, so recognize them ourselves. The server owns
    // the cross-connection channel registry and intercepts these before the SQL engine.
    if let Some(result) = recognize_listen(sql) {
        return result;
    }
    if let Some(result) = recognize_unlisten(sql) {
        return result;
    }
    if let Some(result) = recognize_notify(sql) {
        return result;
    }
    // `CREATE SEQUENCE ...` — sqlparser's own grammar accepts the six options in only one fixed
    // order and would reject e.g. `START 100 INCREMENT 5`; drive it ourselves so any order (and
    // `INCREMENT` without `BY`) is accepted, matching the reference engine.
    if let Some(result) = recognize_create_sequence(sql) {
        return result;
    }
    if let Some(result) = recognize_alter_sequence(sql) {
        return result;
    }
    // `ALTER TABLE parent {ATTACH|DETACH} PARTITION child [FOR VALUES <bound>]` — sqlparser rejects
    // the `FOR VALUES` bound tail, so drive this form ourselves (plain `ALTER TABLE` actions still go
    // through the generic parser). The bound reuses the `PARTITION OF` grammar via a synthetic parse.
    if let Some(result) = recognize_alter_partition(sql) {
        return result;
    }
    // `FETCH` / `MOVE`: sqlparser has no `MOVE` statement and reads a direction count as an unsigned
    // number, refusing `ABSOLUTE -1`. Both share one direction grammar, parsed here.
    if let Some(result) = recognize_fetch_or_move(sql) {
        return result;
    }
    let dialect = NusaParserDialect;
    // `WITH x AS [NOT] MATERIALIZED (...)`: sqlparser only parses the CTE materialization keyword for
    // one specific built-in dialect (a hardcoded `dialect_of!` check a custom `Dialect` cannot opt
    // into), so it would reject the keyword here. Tokenize, drop the hint keyword, carry the hint on
    // the CTE's name, and parse the remaining tokens as an ordinary CTE (see `convert_cte`).
    let mut tokens = Tokenizer::new(&dialect, sql)
        .tokenize_with_location()
        .map_err(|e| Error::Syntax(e.to_string()))?;
    // Before any rewrite mints a marker: no user-written name may pass for one.
    unique_index::refuse_forged_markers(&tokens)?;
    fk_set_columns::refuse_forged_marker(&tokens)?;
    strip_cte_materialized_hint(&mut tokens);
    // `OVER ( ... EXCLUDE {CURRENT ROW|GROUP|TIES|NO OTHERS} )`: sqlparser does not parse the frame
    // `EXCLUDE` clause (its `WindowFrame` records no exclusion), so strip it here, capture the mode,
    // and rewrite the inline window into a uniquely-named synthetic window that carries the mode
    // through to conversion. See `strip_window_exclude`.
    strip_window_exclude(&mut tokens)?;
    // `<expr> IS [NOT] JSON [VALUE|SCALAR|ARRAY|OBJECT] [WITH|WITHOUT UNIQUE [KEYS]]`: sqlparser
    // (0.62, the latest mainline) cannot parse this postfix operator. Rewrite each occurrence into
    // `<expr> IS DISTINCT FROM __nusadb_isjson_<n>` — an IS-predicate of the same precedence, so
    // sqlparser binds the identical left operand — and record the mode per sentinel. See
    // `strip_is_json`.
    strip_is_json(&mut tokens)?;
    // `ORDER BY <key> USING <op>`: sqlparser has no operator field on its sort key (only ASC/DESC),
    // so rewrite `USING <` / `USING >` to the equivalent `ASC` / `DESC` keyword before parsing.
    rewrite_order_by_using(&mut tokens);
    // `(expr).*`: sqlparser accepts only an identifier after the `.` of a parenthesized operand, so
    // turn the `*` into an unquoted word (one the tokenizer never produces itself) that the
    // converter builds into the field expansion.
    rewrite_composite_star(&mut tokens);
    // `<expr> BETWEEN [NOT] {SYMMETRIC|ASYMMETRIC} <low> AND <high>`: sqlparser has no grammar for the
    // symmetry keyword. Wrap the lower bound in a marker function so the node parses, and flag it in
    // conversion; `ASYMMETRIC` (the default) is simply dropped.
    rewrite_between_symmetric(&mut tokens)?;
    // `EXCLUDE (col WITH =, ...)` table constraint: sqlparser has no grammar for it. Rewrite the
    // equality form to the equivalent `UNIQUE (col, ...)`; other operators are refused.
    rewrite_exclude_constraint(&mut tokens)?;
    // `CHECK (...) DEFERRABLE` / `NOT NULL DEFERRABLE`: refused with `0A000`, the timing words that
    // change nothing (`NOT DEFERRABLE`, `INITIALLY IMMEDIATE`) dropped. After the `EXCLUDE` rewrite,
    // which consumes its own constraint's words.
    strip_check_characteristics(&mut tokens)?;
    // `CREATE VIEW ... WITH [LOCAL|CASCADED] CHECK OPTION`: sqlparser (0.62) has no grammar for the
    // trailing check-option clause, so strip it here and remember it — the flag is re-attached to the
    // parsed `CreateView` below (a statement-level property, applied after conversion).
    let view_check_option = strip_view_check_option(&mut tokens);
    // `INSERT INTO t OVERRIDING {SYSTEM|USER} VALUE ...`: sqlparser has no grammar for the clause, so
    // strip it here and re-attach the mode to the parsed `INSERT` below.
    let insert_overriding = strip_insert_overriding(&mut tokens);
    // `WITH RECURSIVE t(...) AS (...) CYCLE c SET mark USING path ...`: sqlparser errors at `CYCLE`,
    // so strip each such clause here and re-attach it to the matching CTE after parsing.
    let cte_cycles = strip_cte_cycle(&mut tokens)?;
    // `CREATE UNLOGGED TABLE`: sqlparser has no grammar for the keyword. The table is created
    // WAL-logged like any other — this engine's WAL is its only durable copy, so honouring the
    // keyword as a plain table keeps every query identical while promising MORE durability than
    // the reference engine's unlogged contract (which truncates the table on crash), never less.
    strip_unlogged_table(&mut tokens);
    // `LIKE src {INCLUDING | EXCLUDING} <option>`: sqlparser cannot parse the option list in the
    // parenthesized form, so strip it here and re-attach the collected options after parsing.
    let like_options = strip_like_including(&mut tokens)?;
    refuse_like_beside_other_elements(&tokens)?;
    // `ON CONFLICT (cols) WHERE pred`: sqlparser has no grammar for the inference predicate, so
    // carry it in a marker the `ON CONFLICT` conversion takes back out.
    unique_index::rewrite_conflict_where(&mut tokens);
    // `ON DELETE SET NULL (cols)`: sqlparser has no grammar for the column list, so carry it in a
    // marker inside the referenced column list the foreign key conversion splits back out.
    fk_set_columns::rewrite_set_columns(&mut tokens)?;
    // `CREATE TABLE kv (key text, ...)`: a column named `key`, `index`, `fulltext` or `spatial`
    // would be read as the start of an inline index clause; read it as the column's name.
    column_words::demote_index_words_in_column_lists(&mut tokens);
    let mut statements = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .with_tokens_with_locations(tokens)
        .parse_statements()
        .map_err(|e| Error::Syntax(e.to_string()))?;
    match statements.len() {
        1 => {
            let mut stmt = convert_statement(statements.remove(0))?;
            if view_check_option {
                stmt = apply_view_check_option(stmt)?;
            }
            if let Some(mode) = insert_overriding {
                stmt = apply_insert_overriding(stmt, mode)?;
            }
            if !cte_cycles.is_empty() {
                apply_cte_cycles(&mut stmt, cte_cycles)?;
            }
            if let Some(options) = like_options {
                stmt = apply_like_options(stmt, options)?;
            }
            Ok(stmt)
        },
        0 => Err(Error::Empty),
        n => Err(Error::MultipleStatements(n)),
    }
}

/// Detect and remove the `UNLOGGED` keyword of `CREATE UNLOGGED TABLE` (sqlparser has no grammar
/// for it). Only the exact statement-leading `CREATE UNLOGGED TABLE` run is matched, so an
/// identifier or string elsewhere is never touched. See the call site for why dropping the
/// keyword is honest here.
fn strip_unlogged_table(tokens: &mut Vec<TokenWithSpan>) {
    let meaningful: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| !matches!(t.token, Token::Whitespace(_)))
        .map(|(i, _)| i)
        .collect();
    if let [c, u, t, ..] = meaningful.as_slice()
        && word_ci(tokens.get(*c), "create")
        && word_ci(tokens.get(*u), "unlogged")
        && word_ci(tokens.get(*t), "table")
    {
        tokens.remove(*u);
    }
}

/// Detect and remove every `{INCLUDING | EXCLUDING} <option>` pair after a `LIKE` clause in a
/// `CREATE TABLE` statement (sqlparser has no grammar for the parenthesized form's option list),
/// returning the collected [`ast::LikeOptions`]. `INCLUDING ALL` turns every option on;
/// `EXCLUDING` (and absence) leaves an option off. `COMMENTS`/`STATISTICS`/`STORAGE`/`COMPRESSION`
/// are accepted without a flag — the engine stores nothing under them to copy. An unknown option
/// word is a syntax error, exactly like the reference engine. The caller re-attaches the options
/// via [`apply_like_options`].
fn strip_like_including(
    tokens: &mut Vec<TokenWithSpan>,
) -> Result<Option<ast::LikeOptions>, Error> {
    fn meaningful(tokens: &[TokenWithSpan]) -> Vec<usize> {
        tokens
            .iter()
            .enumerate()
            .filter(|(_, t)| !matches!(t.token, Token::Whitespace(_)))
            .map(|(i, _)| i)
            .collect()
    }
    // Only a CREATE ... TABLE statement has the clause; `INCLUDING`/`EXCLUDING` are not part of
    // any expression grammar, so nothing else can be mis-matched once guarded here.
    {
        let m = meaningful(tokens);
        let is_table_kw = |i: usize| m.get(i).is_some_and(|&p| word_ci(tokens.get(p), "table"));
        if !(m.first().is_some_and(|&p| word_ci(tokens.get(p), "create"))
            && (is_table_kw(1) || is_table_kw(2) || is_table_kw(3)))
        {
            return Ok(None);
        }
    }
    let mut options = ast::LikeOptions::default();
    let mut stripped = false;
    loop {
        let m = meaningful(tokens);
        let mut saw_like = false;
        let mut found = None;
        for (k, &pos) in m.iter().enumerate() {
            if word_ci(tokens.get(pos), "like") {
                saw_like = true;
            }
            if !saw_like {
                continue;
            }
            let including = word_ci(tokens.get(pos), "including");
            if !including && !word_ci(tokens.get(pos), "excluding") {
                continue;
            }
            let Some(&opt_pos) = m.get(k + 1) else {
                return Err(Error::Syntax(format!(
                    "expected an option after {}",
                    if including { "INCLUDING" } else { "EXCLUDING" }
                )));
            };
            let Some(Token::Word(w)) = tokens.get(opt_pos).map(|t| &t.token) else {
                return Err(Error::Syntax(
                    "expected an option word after INCLUDING/EXCLUDING".to_owned(),
                ));
            };
            let opt = w.value.to_ascii_lowercase();
            match opt.as_str() {
                "defaults" => options.defaults = including,
                "constraints" => options.constraints = including,
                "indexes" => options.indexes = including,
                "identity" => options.identity = including,
                "generated" => options.generated = including,
                // Accepted with nothing stored under them to copy: comments are accepted and
                // discarded at COMMENT time, and the physical knobs do not exist in this engine.
                "comments" | "statistics" | "storage" | "compression" => {},
                "all" => {
                    options = if including {
                        ast::LikeOptions {
                            defaults: true,
                            constraints: true,
                            indexes: true,
                            identity: true,
                            generated: true,
                        }
                    } else {
                        ast::LikeOptions::default()
                    };
                },
                other => {
                    return Err(Error::Syntax(format!(
                        "syntax error at or near \"{other}\"; LIKE options are ALL, DEFAULTS, \
                         CONSTRAINTS, INDEXES, IDENTITY, GENERATED, COMMENTS, STATISTICS, \
                         STORAGE, COMPRESSION"
                    )));
                },
            }
            found = Some((pos, opt_pos));
            break;
        }
        let Some((pos, opt_pos)) = found else { break };
        tokens.drain(pos..=opt_pos);
        stripped = true;
    }
    Ok(if stripped { Some(options) } else { None })
}

/// Refuse a `CREATE TABLE` whose element list holds a `LIKE` clause beside another element (a
/// column, a constraint or a second `LIKE`): only a list that is one `LIKE` clause is read, and
/// the generic parser would report the rest as a syntax error at the comma.
fn refuse_like_beside_other_elements(tokens: &[TokenWithSpan]) -> Result<(), Error> {
    let m: Vec<&Token> = tokens
        .iter()
        .map(|t| &t.token)
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    let word = |t: Option<&&Token>, w: &str| matches!(t, Some(Token::Word(x)) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
    if !word(m.first(), "create") {
        return Ok(());
    }
    let Some(table) = (1..=3).find(|&i| word(m.get(i), "table")) else {
        return Ok(());
    };
    let mut at = table + 1;
    if word(m.get(at), "if") && word(m.get(at + 1), "not") && word(m.get(at + 2), "exists") {
        at += 3;
    }
    // The table's name: words joined by dots.
    while matches!(m.get(at), Some(Token::Word(_))) {
        at += 1;
        if matches!(m.get(at), Some(Token::Period)) {
            at += 1;
        } else {
            break;
        }
    }
    if !matches!(m.get(at), Some(Token::LParen)) {
        return Ok(());
    }
    let mut depth = 0usize;
    let mut elements = 0usize;
    let mut likes = 0usize;
    let mut element_start = true;
    for t in m.iter().skip(at) {
        match t {
            Token::LParen => {
                depth += 1;
                if depth == 1 {
                    continue;
                }
            },
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            },
            Token::Comma if depth == 1 => {
                element_start = true;
                continue;
            },
            _ => {},
        }
        if element_start && depth == 1 {
            elements += 1;
            if word(Some(t), "like") {
                likes += 1;
            }
        }
        element_start = false;
    }
    if likes > 0 && elements > 1 {
        return unsupported(
            "CREATE TABLE with a LIKE clause beside another column, constraint or LIKE clause",
        );
    }
    Ok(())
}

/// Re-attach stripped `LIKE ... INCLUDING/EXCLUDING` options to the parsed `CREATE TABLE`. Valid
/// only when the statement actually has a `LIKE` clause; anywhere else is a surface error.
fn apply_like_options(
    stmt: ast::Statement,
    options: ast::LikeOptions,
) -> Result<ast::Statement, Error> {
    match stmt {
        ast::Statement::CreateTable(mut ct) if ct.like_source.is_some() => {
            ct.like_options = options;
            Ok(ast::Statement::CreateTable(ct))
        },
        _ => unsupported("INCLUDING/EXCLUDING options outside CREATE TABLE (LIKE ...)"),
    }
}

/// Detect and remove a trailing `WITH [LOCAL | CASCADED] CHECK OPTION` (sqlparser has no grammar for
/// it), returning whether it was present. Only the exact trailing keyword run — ignoring whitespace
/// and a final `;` — is matched, so a view body is never touched. The caller applies the flag via
/// [`apply_view_check_option`].
fn strip_view_check_option(tokens: &mut Vec<TokenWithSpan>) -> bool {
    // Positions of the "meaningful" tokens (skip whitespace and a trailing EOF / `;`).
    let meaningful: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            !matches!(
                t.token,
                Token::Whitespace(_) | Token::EOF | Token::SemiColon
            )
        })
        .map(|(i, _)| i)
        .collect();
    let m = meaningful.len();
    if m < 3 {
        return false;
    }
    // `word(k)` is the k-th meaningful token from the end (`word(1)` is the last).
    let word = |k: usize, kw: &str| {
        m.checked_sub(k)
            .and_then(|j| meaningful.get(j))
            .and_then(|&idx| tokens.get(idx))
            .is_some_and(|t| word_ci(Some(t), kw))
    };
    if !word(1, "option") || !word(2, "check") {
        return false;
    }
    // `WITH CHECK OPTION`, or `WITH {LOCAL|CASCADED} CHECK OPTION`.
    let with_k = if m >= 4 && (word(3, "local") || word(3, "cascaded")) {
        if !word(4, "with") {
            return false;
        }
        4
    } else if word(3, "with") {
        3
    } else {
        return false;
    };
    let (Some(&with_pos), Some(&last_pos)) = (meaningful.get(m - with_k), meaningful.get(m - 1))
    else {
        return false;
    };
    tokens.drain(with_pos..=last_pos);
    true
}

/// Re-attach a stripped `WITH CHECK OPTION` to a parsed `CREATE VIEW`. It is valid only on a plain
/// (non-materialized) view; anywhere else is a surface error.
fn apply_view_check_option(stmt: ast::Statement) -> Result<ast::Statement, Error> {
    match stmt {
        ast::Statement::CreateView(mut cv) => {
            if cv.materialized {
                return unsupported("WITH CHECK OPTION on a materialized view");
            }
            cv.check_option = true;
            Ok(ast::Statement::CreateView(cv))
        },
        _ => unsupported("WITH CHECK OPTION is only valid on CREATE VIEW"),
    }
}

/// Detect and remove an `OVERRIDING {SYSTEM | USER} VALUE` clause (sqlparser has no grammar for it),
/// returning its mode. The clause sits between an INSERT's target and its row source; only the exact
/// three-keyword run is matched and drained, so nothing else is touched. The caller applies the mode
/// via [`apply_insert_overriding`].
fn strip_insert_overriding(tokens: &mut Vec<TokenWithSpan>) -> Option<ast::Overriding> {
    let meaningful: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| !matches!(t.token, Token::Whitespace(_)))
        .map(|(i, _)| i)
        .collect();
    for window in meaningful.windows(3) {
        let [a, b, c] = *window else { continue };
        if !word_ci(tokens.get(a), "overriding") || !word_ci(tokens.get(c), "value") {
            continue;
        }
        let mode = if word_ci(tokens.get(b), "system") {
            ast::Overriding::SystemValue
        } else if word_ci(tokens.get(b), "user") {
            ast::Overriding::UserValue
        } else {
            continue;
        };
        tokens.drain(a..=c);
        return Some(mode);
    }
    None
}

/// Re-attach a stripped `OVERRIDING` clause to a parsed `INSERT`. It is valid only there.
fn apply_insert_overriding(
    stmt: ast::Statement,
    mode: ast::Overriding,
) -> Result<ast::Statement, Error> {
    match stmt {
        ast::Statement::Insert(mut ins) => {
            ins.overriding = Some(mode);
            Ok(ast::Statement::Insert(ins))
        },
        _ => unsupported("OVERRIDING { SYSTEM | USER } VALUE is only valid in INSERT"),
    }
}

/// Rewrite `ORDER BY <key> USING <op>` to the equivalent `ASC` / `DESC` sort direction, which
/// sqlparser's sort key can represent (it has no ordering-operator field). Per the SQL standard,
/// `USING <` orders ascending and `USING >` descending. Only `USING` immediately followed (ignoring
/// whitespace) by a `<` or `>` comparison operator is touched — `JOIN ... USING (cols)` is followed
/// by `(`, and `CONVERT(... USING x)` / `DELETE ... USING t` by an identifier, so none of those ever
/// precede a comparison operator and none are affected. A non-strict or unknown operator (`<=`, a
/// custom one) is left as-is, so the parser reports it rather than this silently guessing a direction.
fn rewrite_order_by_using(tokens: &mut Vec<TokenWithSpan>) {
    use sqlparser::keywords::Keyword;
    let is_using = |t: Option<&TokenWithSpan>| matches!(t, Some(t) if matches!(&t.token, Token::Word(w) if w.keyword == Keyword::USING));
    // Cheap guard: only walk when a `USING` word is present at all.
    if !tokens.iter().any(|t| is_using(Some(t))) {
        return;
    }
    let is_nonws = |t: Option<&TokenWithSpan>| matches!(t, Some(t) if !matches!(t.token, Token::Whitespace(_)));
    let next_nonws = |toks: &[TokenWithSpan], from: usize| {
        (from + 1..toks.len()).find(|&j| is_nonws(toks.get(j)))
    };
    let mut i = 0;
    while i < tokens.len() {
        if is_using(tokens.get(i))
            && let Some(j) = next_nonws(tokens, i)
        {
            let dir = tokens.get(j).and_then(|t| match t.token {
                Token::Lt => Some("ASC"),
                Token::Gt => Some("DESC"),
                _ => None,
            });
            if let Some(dir) = dir {
                // Replace `USING <op>` (indices `i..=j`, spanning any whitespace between them) with a
                // single ASC/DESC keyword word; the parser then binds it as an ordinary sort direction.
                let replacement = TokenWithSpan::wrap(Token::make_word(dir, None));
                let _: Vec<TokenWithSpan> = tokens.splice(i..=j, [replacement]).collect();
                continue; // the list shifted; re-examine from the same position
            }
        }
        i += 1;
    }
}

/// Rewrite the `*` of `(expr).*` into an unquoted word `*`, so the generic parser reads it as a
/// field access, which conversion turns into [`ast::Expr::AllFields`]. The tokenizer never yields
/// such a word itself (a bare `*` is always the multiplication token and a quoted `"*"` keeps its
/// quotes), so a field really named `*` is not mistaken for the expansion. Only a `*` that
/// directly follows `).` is touched; a `table.*` wildcard, a multiplication, and `COUNT(*)` keep
/// their meaning.
fn rewrite_composite_star(tokens: &mut [TokenWithSpan]) {
    let meaningful: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| !matches!(t.token, Token::Whitespace(_)))
        .map(|(i, _)| i)
        .collect();
    for window in meaningful.windows(3) {
        let [paren, dot, star] = window else {
            continue;
        };
        let shape = (
            tokens.get(*paren).map(|t| &t.token),
            tokens.get(*dot).map(|t| &t.token),
            tokens.get(*star).map(|t| &t.token),
        );
        if matches!(
            shape,
            (Some(Token::RParen), Some(Token::Period), Some(Token::Mul))
        ) && let Some(t) = tokens.get_mut(*star)
        {
            t.token = Token::make_word("*", None);
        }
    }
}

/// Rewrite an `EXCLUDE` table constraint, which sqlparser has no grammar for, before parsing.
///
/// Two shapes come out of it:
///
/// - Every element a plain column `WITH =` and no `WHERE` clause: the constraint is exactly a
///   `UNIQUE` constraint over those columns (same row-conflict and NULL semantics), so it is rewritten
///   to `UNIQUE (a, b)` and enforced by a unique index.
/// - Anything else (a `&&` element, an expression element, a `WHERE` predicate): the constraint is
///   rewritten to `CHECK (__nusadb_exclude('<method>', <expr>, '<op>', ..., [(<predicate>)]))`. The
///   marker call is a plain function-call expression, so sqlparser parses each element and the
///   predicate as ordinary expressions; conversion (`parser::exclusion`) turns the marker back into
///   an exclusion constraint.
///
/// Only the `=` and `&&` operators and the `btree` / `gist` access-method names are accepted;
/// anything else is refused with `0A000` rather than mishandled. The constraint form is told apart
/// from a window `EXCLUDE` (already stripped) and a SELECT-item `EXCLUDE` by the `WITH` inside its
/// parentheses.
#[allow(
    clippy::too_many_lines,
    reason = "one scan locating the method, element list, WHERE clause and refused suffixes"
)]
fn rewrite_exclude_constraint(tokens: &mut Vec<TokenWithSpan>) -> Result<(), Error> {
    use sqlparser::keywords::Keyword;
    if !tokens.iter().any(|t| word_ci(Some(t), "exclude")) {
        return Ok(());
    }
    let nonws = |toks: &[TokenWithSpan], from: usize| -> Option<usize> {
        (from + 1..toks.len())
            .find(|&j| !matches!(toks.get(j).map(|t| &t.token), Some(Token::Whitespace(_))))
    };
    let mut i = 0;
    while i < tokens.len() {
        if !word_ci(tokens.get(i), "exclude") {
            i += 1;
            continue;
        }
        // Optional `USING <method>` between `EXCLUDE` and the element list.
        let Some(mut open) = nonws(tokens, i) else {
            break;
        };
        let mut method: Option<usize> = None;
        if word_ci(tokens.get(open), "using") {
            let Some(m) = nonws(tokens, open) else { break };
            let Some(after) = nonws(tokens, m) else { break };
            method = Some(m);
            open = after;
        }
        // The element list opens with `(`; otherwise this `EXCLUDE` is not the constraint form.
        if !matches!(tokens.get(open).map(|t| &t.token), Some(Token::LParen)) {
            i += 1;
            continue;
        }
        let Some(close) = matching_paren(tokens, open) else {
            i += 1;
            continue;
        };
        let has_with = depth_one_tokens(tokens, open, close)
            .any(|t| matches!(&t.token, Token::Word(w) if w.keyword == Keyword::WITH));
        if !has_with {
            // A SELECT-item `EXCLUDE (col, ...)` has no `WITH` — leave it for the ordinary parser.
            i += 1;
            continue;
        }
        // Only a table constraint is rewritten: one opening a table's element list or following a
        // comma in it (`(`, `,`), or added by `ALTER TABLE ... ADD`, each optionally named with
        // `CONSTRAINT name`. Anywhere else (after a column's type, as a column default) it is
        // refused here, so the rewrite's marker never reaches the statement.
        if !exclude_in_table_constraint_position(tokens, i) {
            return Err(Error::Unsupported(
                "EXCLUDE is a table constraint: declare it in the table's constraint list \
                 (CREATE TABLE t (..., EXCLUDE ...)) or with ALTER TABLE t ADD [CONSTRAINT name] \
                 EXCLUDE ..., not on a column"
                    .to_owned(),
            ));
        }
        let method_name = match method {
            None => "gist".to_owned(),
            Some(m) => {
                let name = match tokens.get(m).map(|t| &t.token) {
                    Some(Token::Word(w)) => w.value.to_lowercase(),
                    _ => String::new(),
                };
                if name != "btree" && name != "gist" {
                    return Err(Error::Unsupported(format!(
                        "EXCLUDE USING {name} is not supported (the access method must be btree \
                         or gist)"
                    )));
                }
                name
            },
        };
        // An optional `WHERE (predicate)` partial-constraint clause after the element list.
        let mut end = close;
        let mut predicate: Option<(usize, usize)> = None;
        if let Some(w) = nonws(tokens, close)
            && word_ci(tokens.get(w), "where")
        {
            let p_open = nonws(tokens, w)
                .filter(|&p| matches!(tokens.get(p).map(|t| &t.token), Some(Token::LParen)))
                .ok_or_else(|| {
                    Error::Syntax(
                        "an EXCLUDE constraint's WHERE predicate must be parenthesized".to_owned(),
                    )
                })?;
            let p_close = matching_paren(tokens, p_open).ok_or_else(|| {
                Error::Syntax("unbalanced parentheses in an EXCLUDE WHERE predicate".to_owned())
            })?;
            predicate = Some((p_open, p_close));
            end = p_close;
        }
        // `INCLUDE` is not supported. Constraint characteristics (`[NOT] DEFERRABLE`, `INITIALLY
        // {DEFERRED | IMMEDIATE}`) are read here: the `UNIQUE` form leaves them for the ordinary
        // grammar, the marker form carries them in its call (see `exclusion::rewrite_method`).
        if let Some(next) = nonws(tokens, end)
            && word_ci(tokens.get(next), "include")
        {
            return Err(Error::Unsupported(
                "EXCLUDE ... INCLUDE (...) is not supported".to_owned(),
            ));
        }
        let (deferral, characteristics_end) = exclude_characteristics(tokens, end)?;
        let elements = parse_exclude_elements(tokens, open, close)?;
        let all_plain_eq = elements.iter().all(|(expr, op)| {
            op == "="
                && expr.len() == 1
                && matches!(expr.first().map(|t| &t.token), Some(Token::Word(_)))
        });
        let predicate_tokens: Option<Vec<TokenWithSpan>> = predicate
            .map(|(p_open, p_close)| tokens.get(p_open..=p_close).unwrap_or_default().to_vec());
        let unique_form = all_plain_eq && predicate_tokens.is_none();
        if !unique_form {
            end = characteristics_end;
        }
        let method_name = exclusion::rewrite_method(&method_name, deferral);
        let repl = exclude_replacement(all_plain_eq, method_name, elements, predicate_tokens);
        let n = repl.len();
        let _: Vec<TokenWithSpan> = tokens.splice(i..=end, repl).collect();
        i += n;
    }
    Ok(())
}

/// Constraint characteristics after a `CHECK (...)` or a `NOT NULL` constraint, which the generic
/// grammar has no place for. Such a constraint is checked by each statement and cannot be deferred:
/// `DEFERRABLE` / `INITIALLY DEFERRED` is refused with `0A000`; `NOT DEFERRABLE` and
/// `INITIALLY IMMEDIATE`, which say exactly that, are dropped.
fn strip_check_characteristics(tokens: &mut Vec<TokenWithSpan>) -> Result<(), Error> {
    let starts = |t: Option<&TokenWithSpan>| {
        ["deferrable", "initially", "not"]
            .iter()
            .any(|w| word_ci(t, w))
    };
    let nonws = |toks: &[TokenWithSpan], from: usize| -> Option<usize> {
        (from + 1..toks.len())
            .find(|&j| !matches!(toks.get(j).map(|t| &t.token), Some(Token::Whitespace(_))))
    };
    let mut i = 0;
    while i < tokens.len() {
        // The token a constraint's characteristics would follow, and the constraint's kind.
        let found = if word_ci(tokens.get(i), "check") {
            nonws(tokens, i)
                .filter(|&open| matches!(tokens.get(open).map(|t| &t.token), Some(Token::LParen)))
                .and_then(|open| matching_paren(tokens, open))
                .map(|close| (close, "CHECK"))
        } else if word_ci(tokens.get(i), "not") {
            nonws(tokens, i)
                .filter(|&n| word_ci(tokens.get(n), "null"))
                .map(|n| (n, "NOT NULL"))
        } else {
            None
        };
        let Some((end, kind)) = found else {
            i += 1;
            continue;
        };
        if !nonws(tokens, end).is_some_and(|n| starts(tokens.get(n))) {
            i = end + 1;
            continue;
        }
        let (deferral, last) = exclude_characteristics(tokens, end)?;
        if deferral.deferrable {
            return Err(Error::Unsupported(format!(
                "{kind} constraints cannot be marked DEFERRABLE"
            )));
        }
        if last > end {
            let _: Vec<TokenWithSpan> = tokens.drain(end + 1..=last).collect();
        }
        i = end + 1;
    }
    Ok(())
}

/// The constraint characteristics following an `EXCLUDE` constraint that ends at token `end`:
/// `[NOT] DEFERRABLE` and `INITIALLY {DEFERRED | IMMEDIATE}`, each at most once and in either order.
/// Returns the timing and the index of the last characteristics token (`end` when there are none).
/// `NOT DEFERRABLE INITIALLY DEFERRED` is a syntax error, as it is for every other constraint.
fn exclude_characteristics(
    tokens: &[TokenWithSpan],
    end: usize,
) -> Result<(ast::Deferral, usize), Error> {
    let nonws = |from: usize| -> Option<usize> {
        (from + 1..tokens.len())
            .find(|&j| !matches!(tokens.get(j).map(|t| &t.token), Some(Token::Whitespace(_))))
    };
    let mut last = end;
    let mut deferrable: Option<bool> = None;
    let mut initially_deferred: Option<bool> = None;
    while let Some(next) = nonws(last) {
        if deferrable.is_none() && word_ci(tokens.get(next), "deferrable") {
            deferrable = Some(true);
            last = next;
        } else if deferrable.is_none()
            && word_ci(tokens.get(next), "not")
            && let Some(d) = nonws(next).filter(|&d| word_ci(tokens.get(d), "deferrable"))
        {
            deferrable = Some(false);
            last = d;
        } else if initially_deferred.is_none() && word_ci(tokens.get(next), "initially") {
            let Some(mode) = nonws(next) else {
                return Err(Error::Syntax(
                    "expected DEFERRED or IMMEDIATE after INITIALLY".to_owned(),
                ));
            };
            initially_deferred = Some(if word_ci(tokens.get(mode), "deferred") {
                true
            } else if word_ci(tokens.get(mode), "immediate") {
                false
            } else {
                return Err(Error::Syntax(
                    "expected DEFERRED or IMMEDIATE after INITIALLY".to_owned(),
                ));
            });
            last = mode;
        } else {
            break;
        }
    }
    let initially_deferred = initially_deferred.unwrap_or(false);
    if deferrable == Some(false) && initially_deferred {
        return Err(Error::Syntax(
            "constraint declared INITIALLY DEFERRED must be DEFERRABLE".to_owned(),
        ));
    }
    Ok((
        ast::Deferral {
            deferrable: deferrable.unwrap_or(initially_deferred),
            initially_deferred,
        },
        last,
    ))
}

/// The tokens an `EXCLUDE` constraint is rewritten to (see [`rewrite_exclude_constraint`]): `UNIQUE
/// (<cols>)` for the plain-column equality form, otherwise `CHECK (__nusadb_exclude('<method>',
/// <expr>, '<op>', ..., [(<predicate>)]))`.
fn exclude_replacement(
    all_plain_eq: bool,
    method: String,
    elements: Vec<(Vec<TokenWithSpan>, String)>,
    predicate: Option<Vec<TokenWithSpan>>,
) -> Vec<TokenWithSpan> {
    let wrap = TokenWithSpan::wrap;
    let mut repl: Vec<TokenWithSpan> = Vec::new();
    if all_plain_eq && predicate.is_none() {
        repl.push(wrap(Token::make_word("UNIQUE", None)));
        repl.push(wrap(Token::LParen));
        for (idx, (expr, _)) in elements.into_iter().enumerate() {
            if idx > 0 {
                repl.push(wrap(Token::Comma));
            }
            repl.extend(expr);
        }
        repl.push(wrap(Token::RParen));
        return repl;
    }
    repl.push(wrap(Token::make_keyword("CHECK")));
    repl.push(wrap(Token::LParen));
    repl.push(wrap(Token::make_word(&exclusion::rewrite_marker(), None)));
    repl.push(wrap(Token::LParen));
    repl.push(wrap(Token::SingleQuotedString(method)));
    // The owned index, filled in when the constraint is registered.
    repl.push(wrap(Token::Comma));
    repl.push(wrap(Token::SingleQuotedString(String::new())));
    for (expr, op) in elements {
        repl.push(wrap(Token::Comma));
        repl.extend(expr);
        repl.push(wrap(Token::Comma));
        repl.push(wrap(Token::SingleQuotedString(op)));
    }
    if let Some(predicate) = predicate {
        repl.push(wrap(Token::Comma));
        repl.extend(predicate);
    }
    repl.push(wrap(Token::RParen));
    repl.push(wrap(Token::RParen));
    repl
}

/// Whether a constraint's stored expression bytes are an exclusion constraint's stored form (see
/// `parser::exclusion`) rather than a `CHECK` predicate.
pub(crate) fn is_exclusion_spec(stored: &[u8]) -> bool {
    exclusion::is_exclusion_spec(stored)
}

/// The catalog text of an exclusion constraint whose stored form is `spec` (tagged; see
/// `parser::exclusion`).
pub(crate) fn tag_exclusion_spec(spec: &str) -> String {
    exclusion::tag(spec)
}

/// The parts of the name of an index of `def`'s key and `INCLUDE` columns, numbered where they
/// repeat (see `parser::index_name`): a column's name, or the part a key expression names.
pub(crate) fn index_name_parts(def: &nusadb_core::IndexDef) -> Vec<String> {
    let expressions = def.key_exprs.iter().map(|sql| {
        let dialect = NusaParserDialect;
        Parser::new(&dialect)
            .with_recursion_limit(SQL_RECURSION_LIMIT)
            .try_with_sql(sql)
            .ok()
            .and_then(|mut parser| parser.parse_expr().ok())
            .and_then(|expr| index_name::expression_part(&expr))
            .unwrap_or_else(|| "expr".to_owned())
    });
    index_name::distinct_parts(
        def.columns
            .iter()
            .cloned()
            .chain(expressions)
            .chain(def.include.iter().cloned()),
    )
}

/// The order a key was declared with, as the definition writes it: `DESC` for a descending key, and
/// `NULLS FIRST` / `NULLS LAST` when the placement is not the default for its direction (last for
/// ascending, first for descending). Empty for a plain ascending key.
#[must_use]
pub(crate) fn key_order(descending: Option<bool>, nulls_first: Option<bool>) -> String {
    let desc = descending == Some(true);
    let mut out = String::new();
    if desc {
        out.push_str("DESC");
    }
    if let Some(first) = nulls_first
        && first != desc
    {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(if first { "NULLS FIRST" } else { "NULLS LAST" });
    }
    out
}

/// Where a result column of a stored query comes from, as the query's text says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColumnSource {
    /// A `CAST(... AS t)` or `...::t` making the whole column: `t`, its length, precision and scale
    /// included.
    Cast(ColumnType),
    /// The column `column` of a relation of the `FROM` list, read through `qualifier` (the
    /// relation's alias, or its name) when the reference names one.
    Column {
        /// The relation the reference names, if it names one.
        qualifier: Option<String>,
        /// The column's name.
        column: String,
    },
    /// Every column of the relation `qualifier` names (`x.*`), or of every relation (`*`).
    All(Option<String>),
    /// Anything else.
    Other,
}

/// A relation of a stored query's `FROM` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FromRelation {
    /// The schema a qualified name names.
    pub(crate) schema: Option<String>,
    /// The relation's name; for a derived table, its alias.
    pub(crate) name: String,
    /// The alias it is read through, if it has one.
    pub(crate) alias: Option<String>,
    /// Whether the alias renames its columns (`AS x (a, b)`), which hides the relation's own names.
    pub(crate) renamed: bool,
    /// For a derived table `(SELECT ...) AS x`, its own shape.
    pub(crate) derived: Option<Box<QueryShape>>,
}

/// What the text of a stored query says of its result columns: where each comes from, and the
/// relations of its `FROM` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueryShape {
    /// Each item of the select list, in order, with the name it is listed under when the text
    /// gives one (an alias, or the name of the column it reads).
    pub(crate) columns: Vec<(Option<String>, ColumnSource)>,
    /// The relations of the `FROM` list, in order.
    pub(crate) relations: Vec<FromRelation>,
    /// Whether a join lists a column of two relations once (`USING`, `NATURAL`), so `*` does
    /// not list every column of each.
    pub(crate) merges: bool,
}

/// The [`QueryShape`] of the stored query `sql`, or `None` when it is not one plain `SELECT`.
pub(crate) fn query_shape(sql: &str) -> Option<QueryShape> {
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .ok()?;
    let Ok(sql::Statement::Query(query)) = parser.parse_statement() else {
        return None;
    };
    query_body_shape(&query)
}

/// [`query_shape`] of a parsed query.
fn query_body_shape(query: &sql::Query) -> Option<QueryShape> {
    if query.with.is_some() {
        return None;
    }
    let sql::SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    let mut columns = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        columns.push(match item {
            sql::SelectItem::UnnamedExpr(expr) => {
                let source = column_source(expr);
                let name = match &source {
                    ColumnSource::Column { column, .. } => Some(column.clone()),
                    _ => None,
                };
                (name, source)
            },
            sql::SelectItem::ExprWithAlias { expr, alias } => {
                (Some(fold_ident(alias)), column_source(expr))
            },
            sql::SelectItem::Wildcard(_) => (None, ColumnSource::All(None)),
            sql::SelectItem::QualifiedWildcard(
                sql::SelectItemQualifiedWildcardKind::ObjectName(name),
                _,
            ) => {
                let last = name.0.last()?;
                (None, ColumnSource::All(Some(fold_part(last).ok()?)))
            },
            _ => return None,
        });
    }
    let mut relations = Vec::new();
    let mut merges = false;
    for from in &select.from {
        relations.push(from_relation(&from.relation)?);
        for join in &from.joins {
            let (sql::JoinOperator::Join(constraint)
            | sql::JoinOperator::Inner(constraint)
            | sql::JoinOperator::Left(constraint)
            | sql::JoinOperator::LeftOuter(constraint)
            | sql::JoinOperator::Right(constraint)
            | sql::JoinOperator::RightOuter(constraint)
            | sql::JoinOperator::FullOuter(constraint)
            | sql::JoinOperator::CrossJoin(constraint)) = &join.join_operator
            else {
                return None;
            };
            merges |= matches!(
                constraint,
                sql::JoinConstraint::Using(_) | sql::JoinConstraint::Natural
            );
            relations.push(from_relation(&join.relation)?);
        }
    }
    Some(QueryShape {
        columns,
        relations,
        merges,
    })
}

/// Where the select-list expression `expr` comes from.
fn column_source(expr: &sql::Expr) -> ColumnSource {
    match expr {
        sql::Expr::Nested(inner) => column_source(inner),
        sql::Expr::Identifier(ident) => ColumnSource::Column {
            qualifier: None,
            column: fold_ident(ident),
        },
        sql::Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let column = parts.last().map(fold_ident).unwrap_or_default();
            let qualifier = parts.get(parts.len() - 2).map(fold_ident);
            ColumnSource::Column { qualifier, column }
        },
        sql::Expr::Cast { data_type, .. } => {
            let data_type =
                ddl::bpchar_as_character(data_type).unwrap_or_else(|| data_type.clone());
            let ty = expr::char_cast_limit(&data_type).map_or_else(
                || convert_data_type(&data_type).ok(),
                |(n, blank_padded)| {
                    Some(if blank_padded {
                        ColumnType::Char(n)
                    } else {
                        ColumnType::VarChar(n)
                    })
                },
            );
            ty.map_or(ColumnSource::Other, ColumnSource::Cast)
        },
        _ => ColumnSource::Other,
    }
}

/// The [`FromRelation`] a `FROM` item names, or `None` for one that is neither a named relation
/// nor a derived table.
fn from_relation(factor: &sql::TableFactor) -> Option<FromRelation> {
    let (alias, renamed) = match factor {
        sql::TableFactor::Table { alias, .. } | sql::TableFactor::Derived { alias, .. } => (
            alias.as_ref().map(|a| fold_ident(&a.name)),
            alias.as_ref().is_some_and(|a| !a.columns.is_empty()),
        ),
        _ => return None,
    };
    match factor {
        sql::TableFactor::Table {
            name, args: None, ..
        } => {
            let parts = name
                .0
                .iter()
                .map(fold_part)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            let (schema, name) = match parts.as_slice() {
                [name] => (None, name.clone()),
                [schema, name] => (Some(schema.clone()), name.clone()),
                _ => return None,
            };
            Some(FromRelation {
                schema,
                name,
                alias,
                renamed,
                derived: None,
            })
        },
        sql::TableFactor::Derived { subquery, .. } => Some(FromRelation {
            schema: None,
            name: alias.clone()?,
            alias,
            renamed,
            derived: Some(Box::new(query_body_shape(subquery)?)),
        }),
        _ => None,
    }
}

/// Whether the SQL text `sql` is a single function call (`lower(email)`), which an index definition
/// writes without parentheses of its own.
pub(crate) fn is_function_call(sql: &str) -> bool {
    let dialect = NusaParserDialect;
    Parser::new(&dialect)
        .with_recursion_limit(SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .ok()
        .and_then(|mut parser| parser.parse_expr().ok())
        .is_some_and(|expr| matches!(expr, sql::Expr::Function(_)))
}

/// The name an index of `table` over `parts` (see [`index_name_parts`]) is given: the first of
/// `<table>_<parts>_idx`, `_idx1`, ... that `taken` says is free.
///
/// # Errors
/// What `taken` returns.
pub(crate) fn choose_index_name<E>(
    table: &str,
    parts: &[String],
    taken: impl FnMut(&str) -> Result<bool, E>,
) -> Result<String, E> {
    index_name::choose(table, parts, taken)
}

/// The predicate text a `CREATE INDEX` is cataloged with, carrying `NULLS NOT DISTINCT` behind a
/// tag (see `parser::unique_index`).
pub(crate) fn tag_index_predicate(
    predicate: Option<String>,
    nulls_not_distinct: bool,
) -> Option<String> {
    unique_index::tag_index_predicate(predicate, nulls_not_distinct)
}

/// A cataloged index predicate split into the partial-index predicate and whether the index is
/// `NULLS NOT DISTINCT`.
pub(crate) fn untag_index_predicate(stored: Option<&str>) -> (Option<&str>, bool) {
    unique_index::untag_index_predicate(stored)
}

/// The top-level `AND` conjuncts of the boolean expression `sql`, so two spellings of one predicate
/// compare equal.
pub(crate) fn predicate_conjuncts(sql: &str) -> Result<Vec<ast::Expr>, Error> {
    unique_index::predicate_conjuncts(sql)
}

/// The stored form inside an exclusion constraint's tagged catalog text; `None` for untagged text.
pub(crate) fn untag_exclusion_spec(stored: &[u8]) -> Option<&str> {
    exclusion::untag(stored)
}

/// Whether `name` is the exclusion constraint's internal marker, reserved from user SQL.
pub(crate) const fn is_reserved_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(exclusion::EXCLUSION_MARKER)
}

/// The `42939` error for a user-written use of the reserved exclusion-constraint marker name.
pub(crate) fn reserved_name_error(name: &str) -> Error {
    Error::Coded {
        message: format!("\"{name}\" is a reserved name (an internal marker)"),
        sqlstate: "42939",
    }
}

/// The tokens of `sql` as the parser reads them, without the white space and comments between
/// them: string literals stand as one token each, apart from the words around them. `None` for
/// text that does not tokenize.
pub(crate) fn significant_tokens(sql: &str) -> Option<Vec<Token>> {
    let tokens = Tokenizer::new(&NusaParserDialect, sql).tokenize().ok()?;
    Some(
        tokens
            .into_iter()
            .filter(|t| !matches!(t, Token::Whitespace(_) | Token::EOF))
            .collect(),
    )
}

/// Every name `sql` writes right before a dot, as the schema of a qualified name stands: an unquoted
/// word folded to lower case, a quoted one as written. A string literal counts only where it names
/// a sequence or a relation by text: the argument of `nextval`, `currval` or `setval`, or a literal
/// cast to `regclass`. Comments and every other literal are passed over, as the parser passes them
/// over. Erring toward more names (a table alias or a row variable before a dot counts too). `None`
/// for text that does not tokenize, whose names are not known.
pub(crate) fn text_qualifiers(sql: &str) -> Option<Vec<String>> {
    let tokens = significant_tokens(sql)?;
    let mut out: Vec<String> = Vec::new();
    let word_is = |token: Option<&Token>, names: &[&str]| {
        matches!(token, Some(Token::Word(w))
            if w.quote_style.is_none() && names.iter().any(|n| w.value.eq_ignore_ascii_case(n)))
    };
    for (at, token) in tokens.iter().enumerate() {
        let name = match token {
            Token::Word(w) if matches!(tokens.get(at + 1), Some(Token::Period)) => {
                if w.quote_style.is_some() {
                    Some(w.value.clone())
                } else {
                    Some(w.value.to_lowercase())
                }
            },
            Token::SingleQuotedString(text) => {
                let called = at >= 2
                    && matches!(tokens.get(at - 1), Some(Token::LParen))
                    && word_is(tokens.get(at - 2), &["nextval", "currval", "setval"]);
                let cast = matches!(tokens.get(at + 1), Some(Token::DoubleColon))
                    && word_is(tokens.get(at + 2), &["regclass"]);
                if called || cast {
                    literal_schema(text)
                } else {
                    None
                }
            },
            _ => None,
        };
        if let Some(name) = name
            && !name.is_empty()
            && !out.contains(&name)
        {
            out.push(name);
        }
    }
    Some(out)
}

/// The schema of the qualified name a string literal spells (`app.ids`, `"App".ids`): quoted as
/// written, unquoted folded to lower case; `None` for an unqualified one.
fn literal_schema(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('"') {
        let (schema, after) = rest.split_once('"')?;
        return after
            .trim_start()
            .starts_with('.')
            .then(|| schema.to_owned());
    }
    let (schema, _) = text.split_once('.')?;
    Some(schema.trim().to_lowercase())
}

/// `sql` with every double-quoted identifier that needs no quoting (lowercase, a plain word, not a
/// keyword) written bare, for messages: a column renamed by `ALTER TABLE ... RENAME COLUMN` reads
/// `period`, not `"period"`. Text that does not tokenize is returned unchanged.
pub(crate) fn display_identifiers(sql: &str) -> String {
    let Ok(tokens) = Tokenizer::new(&NusaParserDialect, sql).tokenize() else {
        return sql.to_owned();
    };
    let plain = |s: &str| {
        s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    tokens
        .iter()
        .map(|t| match t {
            Token::Word(w)
                if w.quote_style == Some('"')
                    && plain(&w.value)
                    && matches!(Token::make_word(&w.value, None), Token::Word(ref bare) if bare.keyword == Keyword::NoKeyword) =>
            {
                w.value.clone()
            },
            other => other.to_string(),
        })
        .collect()
}

/// Parse an exclusion constraint's stored form back into its declaration.
pub(crate) fn parse_exclusion_spec(stored: &str) -> Result<ast::ExclusionDecl, Error> {
    exclusion::parse_spec(stored)
}

/// Whether the `EXCLUDE` at `at` stands where a table constraint does: right after `(`, `,` or
/// `ADD`, with an optional `CONSTRAINT name` in between.
fn exclude_in_table_constraint_position(tokens: &[TokenWithSpan], at: usize) -> bool {
    let mut before = tokens
        .get(..at)
        .unwrap_or_default()
        .iter()
        .rev()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)));
    let mut prev = before.next();
    // `CONSTRAINT <name> EXCLUDE`: look past the name.
    if let (Some(Token::Word(_)), Some(constraint)) =
        (prev.map(|t| &t.token), before.clone().next())
        && word_ci(Some(constraint), "constraint")
    {
        before.next();
        prev = before.next();
    }
    match prev.map(|t| &t.token) {
        Some(Token::LParen | Token::Comma) => true,
        Some(Token::Word(_)) => word_ci(prev, "add"),
        _ => false,
    }
}

/// The index of the `)` that closes the `(` at `open`, if any.
fn matching_paren(tokens: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (k, tok) in tokens.iter().enumerate().skip(open) {
        match &tok.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            },
            _ => {},
        }
    }
    None
}

/// The tokens directly inside the parentheses `open`..`close` (nesting depth one).
fn depth_one_tokens(
    tokens: &[TokenWithSpan],
    open: usize,
    close: usize,
) -> impl Iterator<Item = &TokenWithSpan> {
    let mut depth = 0i32;
    tokens.iter().take(close).skip(open + 1).filter(move |tok| {
        let at_top = depth == 0;
        match &tok.token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {},
        }
        at_top
    })
}

/// Split an `EXCLUDE` element list (`open`..`close` are the enclosing parens) into its elements, each
/// `<expression> WITH <operator>`: the expression's tokens (whitespace trimmed) and the operator text.
/// Only the `=` and `&&` operators are accepted.
fn parse_exclude_elements(
    tokens: &[TokenWithSpan],
    open: usize,
    close: usize,
) -> Result<Vec<(Vec<TokenWithSpan>, String)>, Error> {
    use sqlparser::keywords::Keyword;
    let malformed = || {
        Error::Syntax(
            "malformed EXCLUDE constraint element (expected `<column or expression> WITH <operator>`)"
                .to_owned(),
        )
    };
    let mut elements = Vec::new();
    let mut expr: Vec<TokenWithSpan> = Vec::new();
    let mut op: Option<String> = None;
    let mut depth = 0i32;
    let mut finish = |expr: &mut Vec<TokenWithSpan>, op: &mut Option<String>| {
        let op = op.take().ok_or_else(malformed)?;
        let body: Vec<TokenWithSpan> = std::mem::take(expr)
            .into_iter()
            .skip_while(|t| matches!(t.token, Token::Whitespace(_)))
            .collect();
        let trimmed_len = body.len()
            - body
                .iter()
                .rev()
                .take_while(|t| matches!(t.token, Token::Whitespace(_)))
                .count();
        let body: Vec<TokenWithSpan> = body.into_iter().take(trimmed_len).collect();
        if body.is_empty() || op.is_empty() {
            return Err(malformed());
        }
        if op != "=" && op != "&&" {
            return Err(Error::Unsupported(format!(
                "EXCLUDE operator {op} is not supported (only = and && are)"
            )));
        }
        elements.push((body, op));
        Ok(())
    };
    for tok in tokens.iter().take(close).skip(open + 1) {
        match &tok.token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {},
        }
        if depth == 0 {
            match &tok.token {
                Token::Comma => {
                    finish(&mut expr, &mut op)?;
                    continue;
                },
                Token::Word(w) if w.keyword == Keyword::WITH && op.is_none() => {
                    op = Some(String::new());
                    continue;
                },
                _ => {},
            }
        }
        match op.as_mut() {
            Some(text) => {
                if !matches!(tok.token, Token::Whitespace(_)) {
                    text.push_str(&tok.token.to_string());
                }
            },
            None => expr.push(tok.clone()),
        }
    }
    finish(&mut expr, &mut op)?;
    Ok(elements)
}

/// The marker function the [`rewrite_between_symmetric`] pre-parse wraps a `BETWEEN SYMMETRIC` lower
/// bound in, recognized during conversion (see `parser::expr`). The double-underscore prefix keeps it
/// out of the real function namespace.
pub(super) const SYMMETRIC_BETWEEN_MARKER: &str = "__nusadb_between_symmetric__";

/// Rewrite `BETWEEN [NOT] {SYMMETRIC|ASYMMETRIC} <low> AND <high>` (which sqlparser cannot parse) so
/// it parses as an ordinary `BETWEEN`. `ASYMMETRIC` (the default order-sensitive form) is just
/// dropped; `SYMMETRIC` wraps the lower bound `<low>` in the marker call
/// `<SYMMETRIC_BETWEEN_MARKER>(<low>)` — the conversion unwraps it and flags the node symmetric. The
/// lower bound ends at the `BETWEEN`'s own `AND`, found by skipping any `AND` that belongs to a nested
/// `BETWEEN` (a boolean `AND`/`OR` cannot appear there — it binds looser than a `BETWEEN` operand, so
/// sqlparser would end the bound before it).
fn rewrite_between_symmetric(tokens: &mut Vec<TokenWithSpan>) -> Result<(), Error> {
    use sqlparser::keywords::Keyword;
    if !tokens
        .iter()
        .any(|t| word_ci(Some(t), "symmetric") || word_ci(Some(t), "asymmetric"))
    {
        return Ok(());
    }
    let is_kw = |t: Option<&TokenWithSpan>, kw: Keyword| matches!(t, Some(t) if matches!(&t.token, Token::Word(w) if w.keyword == kw));
    let next_meaningful = |toks: &[TokenWithSpan], from: usize| {
        (from + 1..toks.len())
            .find(|&j| !matches!(toks.get(j).map(|t| &t.token), Some(Token::Whitespace(_))))
    };
    let mut i = 0;
    while i < tokens.len() {
        if !is_kw(tokens.get(i), Keyword::BETWEEN) {
            i += 1;
            continue;
        }
        let Some(j) = next_meaningful(tokens, i) else {
            break;
        };
        if word_ci(tokens.get(j), "asymmetric") {
            tokens.remove(j);
            i += 1;
            continue;
        }
        if !word_ci(tokens.get(j), "symmetric") {
            i += 1;
            continue;
        }
        // `BETWEEN SYMMETRIC` at (i, j). Find the `AND` that ends the lower bound.
        let and_pos = between_symmetric_delimiter(tokens, j)?;
        // Insert the closing `)` before that `AND` first (higher index), so `j` stays valid; then
        // turn `SYMMETRIC` into the marker word and open its paren.
        tokens.insert(and_pos, TokenWithSpan::wrap(Token::RParen));
        if let Some(slot) = tokens.get_mut(j) {
            *slot = TokenWithSpan::wrap(Token::make_word(SYMMETRIC_BETWEEN_MARKER, None));
        }
        tokens.insert(j + 1, TokenWithSpan::wrap(Token::LParen));
        i = j + 2;
    }
    Ok(())
}

/// From the `SYMMETRIC` token at `sym`, return the token index of the `AND` that closes the
/// `BETWEEN`'s lower bound: the first depth-0 `AND` not consumed by a nested `BETWEEN`.
fn between_symmetric_delimiter(tokens: &[TokenWithSpan], sym: usize) -> Result<usize, Error> {
    use sqlparser::keywords::Keyword;
    let mut depth = 0i32;
    let mut nested = 0usize;
    for (k, tok) in tokens.iter().enumerate().skip(sym + 1) {
        match &tok.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            },
            Token::Word(w) if depth == 0 && w.keyword == Keyword::BETWEEN => nested += 1,
            Token::Word(w) if depth == 0 && w.keyword == Keyword::AND => {
                if nested == 0 {
                    return Ok(k);
                }
                nested -= 1;
            },
            _ => {},
        }
    }
    Err(Error::Syntax(
        "BETWEEN SYMMETRIC without a matching AND for its bounds".to_owned(),
    ))
}

/// What a CTE's name carries after [`strip_cte_materialized_hint`] took `AS MATERIALIZED` off it.
pub(super) const CTE_MATERIALIZED_MARK: &str = "\u{0}materialized";

/// What a CTE's name carries after [`strip_cte_materialized_hint`] took `AS NOT MATERIALIZED` off it.
pub(super) const CTE_NOT_MATERIALIZED_MARK: &str = "\u{0}not materialized";

/// Remove the CTE materialization hint (`MATERIALIZED` / `NOT MATERIALIZED`) that appears between a
/// CTE's `AS` and its opening `(`, so the query parses as an ordinary CTE, and append the hint to the
/// CTE's name ([`CTE_MATERIALIZED_MARK`], [`CTE_NOT_MATERIALIZED_MARK`]), which `convert_cte` takes
/// off again into [`ast::Cte::materialized`]. Only the exact `AS [NOT] MATERIALIZED (` shape is
/// touched: the keyword must be immediately preceded (ignoring whitespace) by `AS`, or by `NOT` which
/// is itself preceded by `AS`, and immediately followed by `(`. `CREATE/DROP/REFRESH MATERIALIZED
/// VIEW` never matches (its keyword follows `CREATE`/`VIEW`, not `AS`, and is not followed by `(`).
fn strip_cte_materialized_hint(tokens: &mut Vec<TokenWithSpan>) {
    use sqlparser::keywords::Keyword;
    // `.get`-based (never index) — this workspace denies `indexing_slicing` in production code.
    let is_kw = |t: Option<&TokenWithSpan>, kw: Keyword| matches!(t, Some(t) if matches!(&t.token, Token::Word(w) if w.keyword == kw));
    // Cheap guard: only the rare CTE hint needs the O(n) walk below.
    if !tokens.iter().any(|t| is_kw(Some(t), Keyword::MATERIALIZED)) {
        return;
    }
    let is_nonws = |t: Option<&TokenWithSpan>| matches!(t, Some(t) if !matches!(t.token, Token::Whitespace(_)));
    let next_nonws = |toks: &[TokenWithSpan], from: usize| {
        (from + 1..toks.len()).find(|&j| is_nonws(toks.get(j)))
    };
    let prev_nonws =
        |toks: &[TokenWithSpan], from: usize| (0..from).rev().find(|&j| is_nonws(toks.get(j)));
    let mut i = 0;
    while i < tokens.len() {
        if is_kw(tokens.get(i), Keyword::MATERIALIZED)
            && next_nonws(tokens, i)
                .is_some_and(|j| tokens.get(j).is_some_and(|t| t.token == Token::LParen))
        {
            // The keyword qualifies a CTE only when preceded by `AS` (bare `MATERIALIZED`) or by
            // `NOT` that is itself preceded by `AS` (`NOT MATERIALIZED`). Collect the indices to drop.
            let drop: Option<Vec<usize>> = match prev_nonws(tokens, i) {
                Some(p) if is_kw(tokens.get(p), Keyword::AS) => Some(vec![i]),
                Some(p)
                    if is_kw(tokens.get(p), Keyword::NOT)
                        && prev_nonws(tokens, p)
                            .is_some_and(|pp| is_kw(tokens.get(pp), Keyword::AS)) =>
                {
                    Some(vec![p, i])
                },
                _ => None,
            };
            if let Some(mut idxs) = drop {
                idxs.sort_unstable();
                let mark = if idxs.len() == 1 {
                    CTE_MATERIALIZED_MARK
                } else {
                    CTE_NOT_MATERIALIZED_MARK
                };
                // The `AS` before the hint, then the CTE's name before it (past a column list).
                if let Some(as_at) = idxs.first().and_then(|&first| prev_nonws(tokens, first))
                    && let Some(name_at) = cte_name_before_as(tokens, as_at)
                    && let Some(Token::Word(word)) = tokens.get_mut(name_at).map(|t| &mut t.token)
                {
                    word.value.push_str(mark);
                }
                for idx in idxs.into_iter().rev() {
                    tokens.remove(idx);
                }
                // The list shifted; re-examine from the same position.
                continue;
            }
        }
        i += 1;
    }
}

/// The position of the name of the CTE whose `AS` is at `as_at`: the word before it, past a
/// `(column, ...)` list.
fn cte_name_before_as(tokens: &[TokenWithSpan], as_at: usize) -> Option<usize> {
    let prev = |from: usize| {
        (0..from).rev().find(|&j| {
            tokens
                .get(j)
                .is_some_and(|t| !matches!(t.token, Token::Whitespace(_)))
        })
    };
    let mut at = prev(as_at)?;
    if matches!(tokens.get(at).map(|t| &t.token), Some(Token::RParen)) {
        let mut depth = 0usize;
        loop {
            match tokens.get(at).map(|t| &t.token) {
                Some(Token::RParen) => depth += 1,
                Some(Token::LParen) => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                },
                _ => {},
            }
            at = at.checked_sub(1)?;
        }
        at = prev(at)?;
    }
    matches!(tokens.get(at).map(|t| &t.token), Some(Token::Word(_))).then_some(at)
}

/// The reserved identifier prefix for the synthetic named windows the exclude preprocessor mints.
const EXCLUDE_WINDOW_PREFIX: &str = "__nusadb_excl_win_";

/// A window-frame `EXCLUDE` mode captured from the token stream, plus the token index of the
/// `EXCLUDE` keyword (so the clean spec is the frame text before it).
struct DetectedExclude {
    mode: ast::WindowExclude,
    exclude_idx: usize,
}

/// `true` when `t` is an **unquoted** word equal to `s` (case-insensitive). A quoted identifier
/// (`"over"`) is data, not a keyword, so it never matches.
fn word_ci(t: Option<&TokenWithSpan>, s: &str) -> bool {
    matches!(t, Some(t) if matches!(&t.token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(s)))
}

/// The folded (lowercase) identifier value of a `Token::Word`, or `None` for any other token.
fn word_value(t: Option<&TokenWithSpan>) -> Option<String> {
    match t.map(|t| &t.token) {
        Some(Token::Word(w)) => Some(w.value.to_ascii_lowercase()),
        _ => None,
    }
}

/// Detect and remove each recursive-CTE `CYCLE <col> SET <mark> USING <path>` clause (sqlparser has
/// no grammar for it — it errors at the `CYCLE` keyword). Returns `(cte_name, spec)` for each, keyed
/// so [`apply_cte_cycles`] can re-attach it to the matching CTE after parsing. The multi-column form
/// (`CYCLE a, b ...`) and the marker literals (`TO x DEFAULT y`) are rejected loudly rather than
/// silently dropped — an ignored `CYCLE` would remove the cycle guard.
fn strip_cte_cycle(
    tokens: &mut Vec<TokenWithSpan>,
) -> Result<Vec<(String, ast::CycleSpec)>, Error> {
    // Cheap guard: only walk when a `CYCLE` word is present at all.
    if !tokens.iter().any(|t| word_ci(Some(t), "cycle")) {
        return Ok(Vec::new());
    }
    // Meaningful token indices (skip whitespace / EOF / `;`), so "next"/"prev" ignore layout.
    let mi: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            !matches!(
                t.token,
                Token::Whitespace(_) | Token::EOF | Token::SemiColon
            )
        })
        .map(|(i, _)| i)
        .collect();
    let tok = |p: usize| mi.get(p).and_then(|&i| tokens.get(i));
    let is_kw = |p: usize, kw: &str| word_ci(tok(p), kw);
    let is_rparen = |p: usize| matches!(tok(p).map(|t| &t.token), Some(Token::RParen));
    let is_comma = |p: usize| matches!(tok(p).map(|t| &t.token), Some(Token::Comma));

    let mut specs = Vec::new();
    let mut removals: Vec<(usize, usize)> = Vec::new();
    let mut p = 0;
    while p < mi.len() {
        // The CTE-trailing clause is `) CYCLE <col> {SET | ,} ...`. `CYCLE` is not a reserved word,
        // so it can also be a bare column/table alias (`SELECT count(*) cycle FROM t`); only the full
        // clause shape — a `)` then `CYCLE`, a column word, then `SET` or a `,` — is treated as the
        // clause. Anything else leaves the `CYCLE` token for sqlparser to parse as an alias.
        let is_clause = is_kw(p, "cycle")
            && p > 0
            && is_rparen(p - 1)
            && word_value(tok(p + 1)).is_some()
            && (is_kw(p + 2, "set") || is_comma(p + 2));
        if !is_clause {
            p += 1;
            continue;
        }
        // Parse the clause forward: `CYCLE <col> SET <mark> USING <path>`.
        let syntax = |m: &str| Error::Syntax(format!("malformed CYCLE clause: {m}"));
        let column = word_value(tok(p + 1)).ok_or_else(|| syntax("expected a cycle column"))?;
        // A comma after the column means multiple cycle columns — not supported.
        if matches!(tok(p + 2).map(|t| &t.token), Some(Token::Comma)) {
            return Err(Error::Unsupported(
                "a multi-column CYCLE clause is not supported (use a single cycle column)"
                    .to_owned(),
            ));
        }
        if !is_kw(p + 2, "set") {
            return Err(syntax("expected SET after the cycle column"));
        }
        let mark_column = word_value(tok(p + 3)).ok_or_else(|| syntax("expected a SET column"))?;
        // The marker-literal form `SET mark TO x DEFAULT y` is not modelled (mark is boolean).
        if is_kw(p + 4, "to") {
            return Err(Error::Unsupported(
                "CYCLE ... SET ... TO ... DEFAULT (custom marker values) is not supported; use the \
                 boolean form CYCLE c SET mark USING path"
                    .to_owned(),
            ));
        }
        if !is_kw(p + 4, "using") {
            return Err(syntax("expected USING after the SET column"));
        }
        let path_column =
            word_value(tok(p + 5)).ok_or_else(|| syntax("expected a USING column"))?;
        // Locate the CTE name: from the `)` before `CYCLE`, match parens back to the body's `(`, then
        // `AS`, then the name (skipping an optional `(col, ...)` list).
        let name = cte_name_before_close(&mi, tokens, p - 1)
            .ok_or_else(|| syntax("could not associate the CYCLE clause with a CTE"))?;
        specs.push((
            name,
            ast::CycleSpec {
                column,
                mark_column,
                path_column,
            },
        ));
        // Remove `CYCLE .. <path>` (meaningful positions p..=p+5), spanning any interleaved layout.
        if let (Some(&start), Some(&end)) = (mi.get(p), mi.get(p + 5)) {
            removals.push((start, end));
        }
        p += 6;
    }
    // Drop the clause token ranges from the back so earlier indices stay valid.
    for (start, end) in removals.into_iter().rev() {
        tokens.drain(start..=end);
    }
    Ok(specs)
}

/// Re-attach each captured `CYCLE` spec to its named CTE in the parsed statement's top-level `WITH`
/// list. A `CYCLE` on a CTE that does not exist, or on a non-recursive CTE, is a loud error.
fn apply_cte_cycles(
    stmt: &mut ast::Statement,
    cycles: Vec<(String, ast::CycleSpec)>,
) -> Result<(), Error> {
    let ctes: &mut Vec<ast::Cte> = match stmt {
        ast::Statement::Select(select) => &mut select.with,
        ast::Statement::SetOperation(so) => &mut so.with,
        _ => {
            return Err(Error::Unsupported(
                "a CYCLE clause is only supported on a top-level WITH RECURSIVE query".to_owned(),
            ));
        },
    };
    for (name, spec) in cycles {
        let cte = ctes
            .iter_mut()
            .find(|c| c.name == name)
            .ok_or_else(|| Error::Syntax(format!("CYCLE names an unknown CTE `{name}`")))?;
        if !cte.recursive {
            return Err(Error::InvalidStatement(format!(
                "CYCLE is only valid on a recursive CTE, but `{name}` is not recursive"
            )));
        }
        cte.cycle = Some(spec);
    }
    Ok(())
}

/// Walk back from the CTE body's closing `)` (at meaningful position `close`) to the CTE name: match
/// parens to the body's `(`, expect `AS` before it, then read the name identifier, skipping an
/// optional `(column, ...)` list between the name and `AS`.
fn cte_name_before_close(mi: &[usize], tokens: &[TokenWithSpan], close: usize) -> Option<String> {
    let tok = |p: usize| mi.get(p).and_then(|&i| tokens.get(i));
    let is_lparen = |p: usize| matches!(tok(p).map(|t| &t.token), Some(Token::LParen));
    let is_rparen = |p: usize| matches!(tok(p).map(|t| &t.token), Some(Token::RParen));
    let is_kw = |p: usize, kw: &str| word_ci(tok(p), kw);
    // Match the body parens backward: `close` is a `)`, find its `(`.
    let mut depth = 0i32;
    let mut i = close;
    let body_open = loop {
        if is_rparen(i) {
            depth += 1;
        } else if is_lparen(i) {
            depth -= 1;
            if depth == 0 {
                break i;
            }
        }
        i = i.checked_sub(1)?;
    };
    // `AS` sits just before the body's `(`.
    let as_pos = body_open.checked_sub(1)?;
    if !is_kw(as_pos, "as") {
        return None;
    }
    // Before `AS`: either the name, or a `)` closing the CTE's column list — skip that list.
    let before_as = as_pos.checked_sub(1)?;
    let name_pos = if is_rparen(before_as) {
        let mut d = 0i32;
        let mut j = before_as;
        let list_open = loop {
            if is_rparen(j) {
                d += 1;
            } else if is_lparen(j) {
                d -= 1;
                if d == 0 {
                    break j;
                }
            }
            j = j.checked_sub(1)?;
        };
        list_open.checked_sub(1)?
    } else {
        before_as
    };
    // The name as the query spells it, without a materialization hint the pre-parse appended.
    word_value(tok(name_pos)).map(|name| {
        [CTE_MATERIALIZED_MARK, CTE_NOT_MATERIALIZED_MARK]
            .iter()
            .find_map(|mark| name.strip_suffix(mark).map(str::to_owned))
            .unwrap_or(name)
    })
}

/// Strip the window-frame `EXCLUDE` clause that sqlparser cannot parse, rewriting each affected
/// `OVER ( spec EXCLUDE mode )` into `OVER __nusadb_excl_win_<n>` and recording `<name> -> (spec,
/// mode)` in a thread-local consumed during conversion (see [`expr::install_exclude_windows`] and
/// `convert_window_function`).
///
/// Association is robust — not positional. Each affected window gets a globally unique synthetic
/// name that sqlparser threads verbatim from the exact `OVER` site into the `WindowType::NamedWindow`
/// it produces, so the captured mode reaches exactly the window function it came from even when one
/// statement carries several different `EXCLUDE` clauses. The spec (minus `EXCLUDE`) is re-parsed
/// with sqlparser via a synthetic `count(*) OVER ( spec )` wrapper, so the partition/order/frame
/// grammar is handled by the same parser as everywhere else.
///
/// `EXCLUDE` is structurally always the last element inside `OVER( ... )`, immediately before the
/// closing `)`, after the frame bounds — so detecting it as the trailing `EXCLUDE <mode>` of the
/// balanced `OVER(...)` group is unambiguous. A frame is required (the reference engine treats
/// `OVER (... EXCLUDE ...)` with no frame as a syntax error); that requirement is enforced in
/// `convert_window_function`, which rejects a captured mode whose spec has no frame.
fn strip_window_exclude(tokens: &mut Vec<TokenWithSpan>) -> Result<(), Error> {
    // Cheap guard: the rewrite is only needed when both `OVER` and `EXCLUDE` appear. Always seed the
    // map (clearing any leftover from a prior statement) so conversion never reads a stale entry.
    let has_over = tokens.iter().any(|t| word_ci(Some(t), "over"));
    let has_exclude = tokens.iter().any(|t| word_ci(Some(t), "exclude"));
    if !(has_over && has_exclude) {
        expr::install_exclude_windows(std::collections::HashMap::new());
        return Ok(());
    }
    // The synthetic name prefix is reserved; a statement that already uses it is rejected loudly
    // rather than risk a collision between a user window and a minted one.
    if tokens.iter().any(
        |t| matches!(&t.token, Token::Word(w) if w.value.to_ascii_lowercase().starts_with(EXCLUDE_WINDOW_PREFIX)),
    ) {
        return Err(Error::InvalidStatement(format!(
            "identifiers beginning with `{EXCLUDE_WINDOW_PREFIX}` are reserved"
        )));
    }

    let is_nonws = |t: Option<&TokenWithSpan>| matches!(t, Some(t) if !matches!(t.token, Token::Whitespace(_)));
    let next_nonws = |toks: &[TokenWithSpan], from: usize| {
        (from + 1..toks.len()).find(|&j| is_nonws(toks.get(j)))
    };

    let mut map: std::collections::HashMap<String, (sql::WindowSpec, ast::WindowExclude)> =
        std::collections::HashMap::new();
    let mut counter: u32 = 0;
    let mut i = 0;
    while i < tokens.len() {
        // Find `OVER` immediately followed (ignoring whitespace) by `(`.
        if word_ci(tokens.get(i), "over")
            && let Some(open) = next_nonws(tokens, i)
            && tokens.get(open).is_some_and(|t| t.token == Token::LParen)
            && let Some(close) = matching_rparen(tokens, open)
            && let Some(det) = detect_trailing_exclude(tokens, open, close)
        {
            // Reconstruct the frame spec (everything between `(` and the `EXCLUDE` keyword) and
            // parse it with sqlparser via a synthetic `count(*) OVER ( spec )`.
            let spec_str: String = tokens
                .get(open + 1..det.exclude_idx)
                .unwrap_or(&[])
                .iter()
                .map(|t| t.token.to_string())
                .collect();
            let spec = parse_window_spec(&spec_str)?;
            counter += 1;
            let name = format!("{EXCLUDE_WINDOW_PREFIX}{counter}");
            map.insert(name.clone(), (spec, det.mode));
            // Replace the whole `( spec EXCLUDE mode )` group with the synthetic name reference.
            let replacement = TokenWithSpan::wrap(Token::make_word(&name, None));
            let _: Vec<TokenWithSpan> = tokens.splice(open..=close, [replacement]).collect();
            // Continue scanning after the inserted name token.
            i = open + 1;
            continue;
        }
        i += 1;
    }
    expr::install_exclude_windows(map);
    Ok(())
}

/// The index of the `)` matching the `(` at `open`, tracking nested parens over the token stream.
fn matching_rparen(tokens: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (j, t) in tokens.iter().enumerate().skip(open) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            },
            _ => {},
        }
    }
    None
}

/// Detect a trailing `EXCLUDE {CURRENT ROW | GROUP | TIES | NO OTHERS}` inside the balanced
/// `OVER(...)` group spanning `[open, close]`. Returns the mode and the token index of the
/// `EXCLUDE` keyword, or `None` when the group does not end with an `EXCLUDE` clause.
fn detect_trailing_exclude(
    tokens: &[TokenWithSpan],
    open: usize,
    close: usize,
) -> Option<DetectedExclude> {
    // Non-whitespace inner token indices, in order.
    let inner: Vec<usize> = (open + 1..close)
        .filter(|&j| matches!(tokens.get(j), Some(t) if !matches!(t.token, Token::Whitespace(_))))
        .collect();
    let word_at = |pos: usize, s: &str| word_ci(tokens.get(pos), s);
    // Match from the end: the shortest patterns first would misfire, so test each full shape.
    let n = inner.len();
    let at = |back: usize| inner.get(n.wrapping_sub(back)).copied();
    // `... EXCLUDE NO OTHERS`
    if let (Some(a), Some(b), Some(c)) = (at(3), at(2), at(1))
        && word_at(a, "exclude")
        && word_at(b, "no")
        && word_at(c, "others")
    {
        return Some(DetectedExclude {
            mode: ast::WindowExclude::NoOthers,
            exclude_idx: a,
        });
    }
    // `... EXCLUDE CURRENT ROW`
    if let (Some(a), Some(b), Some(c)) = (at(3), at(2), at(1))
        && word_at(a, "exclude")
        && word_at(b, "current")
        && word_at(c, "row")
    {
        return Some(DetectedExclude {
            mode: ast::WindowExclude::CurrentRow,
            exclude_idx: a,
        });
    }
    // `... EXCLUDE GROUP`
    if let (Some(a), Some(b)) = (at(2), at(1))
        && word_at(a, "exclude")
        && word_at(b, "group")
    {
        return Some(DetectedExclude {
            mode: ast::WindowExclude::Group,
            exclude_idx: a,
        });
    }
    // `... EXCLUDE TIES`
    if let (Some(a), Some(b)) = (at(2), at(1))
        && word_at(a, "exclude")
        && word_at(b, "ties")
    {
        return Some(DetectedExclude {
            mode: ast::WindowExclude::Ties,
            exclude_idx: a,
        });
    }
    None
}

/// Parse a window specification (the text between `OVER (` and `)`, with any `EXCLUDE` already
/// removed) into a [`sql::WindowSpec`] by wrapping it in a synthetic `count(*) OVER ( spec )` call
/// and parsing that expression — so the partition/order/frame grammar is handled by sqlparser.
fn parse_window_spec(spec: &str) -> Result<sql::WindowSpec, Error> {
    let src = format!("count(*) OVER ({spec})");
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(&src)
        .map_err(|e| Error::Syntax(e.to_string()))?;
    let expr = parser
        .parse_expr()
        .map_err(|e| Error::Syntax(e.to_string()))?;
    match expr {
        sql::Expr::Function(f) => match f.over {
            Some(sql::WindowType::WindowSpec(s)) => Ok(s),
            _ => Err(Error::Syntax(
                "malformed window specification before EXCLUDE".to_owned(),
            )),
        },
        _ => Err(Error::Syntax(
            "malformed window specification before EXCLUDE".to_owned(),
        )),
    }
}

/// The reserved identifier prefix for the sentinel names the `IS JSON` preprocessor mints.
const IS_JSON_PREFIX: &str = "__nusadb_isjson_";

/// Rewrite each postfix `<expr> IS [NOT] JSON [VALUE|SCALAR|ARRAY|OBJECT] [(WITH|WITHOUT) UNIQUE
/// [KEYS]]` into `<expr> IS DISTINCT FROM __nusadb_isjson_<n>`, recording `<sentinel> -> (negated,
/// item_type, unique_keys)` in a thread-local consumed during conversion (see
/// [`expr::install_is_json`] and [`expr::convert_is_distinct`]).
///
/// `IS JSON` is a postfix operator on an ARBITRARY left expression, so a naive token rewrite cannot
/// find the operand's left boundary. `IS DISTINCT FROM` is itself an IS-predicate with the SAME
/// precedence as `IS JSON`, so sqlparser parses the identical left operand — no boundary guessing.
/// Association is robust, not positional: each occurrence gets a globally unique sentinel name that
/// sqlparser threads verbatim from the exact predicate site into the `Identifier` it produces, so
/// the captured mode reaches exactly the predicate it came from even when one statement carries
/// several `IS JSON` predicates.
///
/// Only UNQUOTED keyword words match: a quoted `"json"` or a string `'json'` is data and never
/// matches, and a name merely containing `json` (e.g. the function `json_query`) tokenizes as one
/// word, not the bare `JSON` keyword, so it is left untouched.
fn strip_is_json(tokens: &mut Vec<TokenWithSpan>) -> Result<(), Error> {
    // Cheap guard: the rewrite is only needed when an unquoted `json` keyword word appears. Always
    // seed the map (clearing any leftover) so conversion never reads a stale entry.
    if !tokens.iter().any(|t| word_ci(Some(t), "json")) {
        expr::install_is_json(std::collections::HashMap::new());
        return Ok(());
    }
    // The sentinel prefix is reserved; a statement that already uses it is rejected loudly rather
    // than risk a collision between a user identifier and a minted one.
    if tokens.iter().any(
        |t| matches!(&t.token, Token::Word(w) if w.value.to_ascii_lowercase().starts_with(IS_JSON_PREFIX)),
    ) {
        return Err(Error::InvalidStatement(format!(
            "identifiers beginning with `{IS_JSON_PREFIX}` are reserved"
        )));
    }

    let is_nonws = |t: Option<&TokenWithSpan>| matches!(t, Some(t) if !matches!(t.token, Token::Whitespace(_)));
    let next_nonws = |toks: &[TokenWithSpan], from: usize| {
        (from + 1..toks.len()).find(|&j| is_nonws(toks.get(j)))
    };

    let mut map: std::collections::HashMap<String, (bool, ast::JsonItemType, bool)> =
        std::collections::HashMap::new();
    let mut counter: u32 = 0;
    let mut i = 0;
    while i < tokens.len() {
        // The phrase begins at an unquoted `IS` keyword word.
        if !word_ci(tokens.get(i), "is") {
            i += 1;
            continue;
        }
        // `IS [NOT] JSON` — anything else after `IS` is a different IS-predicate, left alone.
        let mut cursor = next_nonws(tokens, i);
        let negated = cursor.is_some_and(|j| word_ci(tokens.get(j), "not"));
        if negated {
            cursor = cursor.and_then(|j| next_nonws(tokens, j));
        }
        let Some(json_idx) = cursor.filter(|&j| word_ci(tokens.get(j), "json")) else {
            i += 1;
            continue;
        };
        // The last token the phrase consumes so far is `JSON`; extend it over the optional
        // item-type word and the optional `(WITH|WITHOUT) UNIQUE [KEYS]` tail.
        let mut last = json_idx;
        let mut item_type = ast::JsonItemType::Value;
        let mut probe = next_nonws(tokens, json_idx);
        if let Some(j) = probe {
            let ty = if word_ci(tokens.get(j), "value") {
                Some(ast::JsonItemType::Value)
            } else if word_ci(tokens.get(j), "scalar") {
                Some(ast::JsonItemType::Scalar)
            } else if word_ci(tokens.get(j), "array") {
                Some(ast::JsonItemType::Array)
            } else if word_ci(tokens.get(j), "object") {
                Some(ast::JsonItemType::Object)
            } else {
                None
            };
            if let Some(ty) = ty {
                item_type = ty;
                last = j;
                probe = next_nonws(tokens, j);
            }
        }
        let mut unique_keys = false;
        if let Some(j) = probe {
            let uniq = if word_ci(tokens.get(j), "with") {
                Some(true)
            } else if word_ci(tokens.get(j), "without") {
                Some(false)
            } else {
                None
            };
            // Only consume `WITH`/`WITHOUT` when it is the `UNIQUE [KEYS]` tail; a bare trailing
            // `WITH` belonging to something else is left in place.
            if let Some(with) = uniq
                && let Some(u) = next_nonws(tokens, j).filter(|&u| word_ci(tokens.get(u), "unique"))
            {
                unique_keys = with;
                last = u;
                if let Some(k) = next_nonws(tokens, u).filter(|&k| word_ci(tokens.get(k), "keys")) {
                    last = k;
                }
            }
        }
        // Mint the sentinel and splice `IS DISTINCT FROM <sentinel>` over the whole phrase `[i..=last]`.
        counter += 1;
        let name = format!("{IS_JSON_PREFIX}{counter}");
        map.insert(name.clone(), (negated, item_type, unique_keys));
        let replacement = [
            TokenWithSpan::wrap(Token::make_word("IS", None)),
            TokenWithSpan::wrap(Token::make_word("DISTINCT", None)),
            TokenWithSpan::wrap(Token::make_word("FROM", None)),
            TokenWithSpan::wrap(Token::make_word(&name, None)),
        ];
        let _: Vec<TokenWithSpan> = tokens.splice(i..=last, replacement).collect();
        // Continue scanning after the four inserted tokens.
        i += 4;
    }
    expr::install_is_json(map);
    Ok(())
}

/// Recognize `VACUUM` and `EXPLAIN VACUUM`, case-insensitive and tolerant of whitespace and a
/// trailing `;`:
///
/// ```text
/// VACUUM [ ( option [value] [, ...] ) ] [ table [ ( column [, ...] ) ] [, ...] ]
/// VACUUM [ FULL ] [ ANALYZE ] [ table [ ( column [, ...] ) ] [, ...] ]
/// ```
///
/// A table name is read by the generic tokenizer, so it may be schema-qualified, quoted and of any
/// case, as in `ANALYZE` and `REINDEX`. The options are `FULL` and `ANALYZE` (`ANALYSE`), each with
/// an optional boolean value in the parenthesized form. Any other option (`VERBOSE`, `FREEZE`,
/// `PARALLEL`, ...) is refused as unsupported, naming it, and so is a column list without
/// `ANALYZE`. Returns `None` for any other statement.
fn recognize_vacuum(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim();
    let mut words = trimmed.split(|c: char| c.is_whitespace() || c == ';' || c == '(');
    let first = words.next()?;
    let is_explain = first.eq_ignore_ascii_case("explain");
    let vacuum_word = if is_explain {
        words.find(|w| !w.is_empty())?
    } else {
        first
    };
    if !vacuum_word.eq_ignore_ascii_case("vacuum") {
        return None;
    }
    let body = if is_explain {
        trimmed.get(first.len()..)?.trim_start()
    } else {
        trimmed
    };
    let vacuum = parse_vacuum(body);
    Some(vacuum.map(|vacuum| {
        if is_explain {
            ast::Statement::Explain(Box::new(vacuum), ast::ExplainOptions::default())
        } else {
            vacuum
        }
    }))
}

/// Parse `body`, a statement starting with the `VACUUM` keyword (see [`recognize_vacuum`]).
fn parse_vacuum(body: &str) -> Result<ast::Statement, Error> {
    let syntax = |e: sqlparser::parser::ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(body)
        .map_err(syntax)?;
    parser.expect_keyword(Keyword::VACUUM).map_err(syntax)?;
    let mut options = ast::VacuumOptions::default();
    if parser.consume_token(&Token::LParen) {
        loop {
            let option = parser.parse_identifier().map_err(syntax)?.value;
            let full = option.eq_ignore_ascii_case("full");
            if !full
                && !option.eq_ignore_ascii_case("analyze")
                && !option.eq_ignore_ascii_case("analyse")
            {
                return unsupported(&format!("VACUUM option {}", option.to_ascii_uppercase()));
            }
            let on = match parser.peek_token().token {
                Token::Comma | Token::RParen | Token::EOF => true,
                _ => vacuum_option_value(&option, &parser.next_token().token)?,
            };
            if full {
                options.full = on;
            } else {
                options.analyze = on;
            }
            if !parser.consume_token(&Token::Comma) {
                parser.expect_token(&Token::RParen).map_err(syntax)?;
                break;
            }
        }
    } else {
        // The unparenthesized options, in the reference grammar's order; a quoted word is a name.
        while let Token::Word(word) = parser.peek_token().token {
            if word.quote_style.is_some() {
                break;
            }
            match word.keyword {
                Keyword::FULL => options.full = true,
                Keyword::ANALYZE => options.analyze = true,
                Keyword::FREEZE | Keyword::VERBOSE => {
                    return unsupported(&format!("VACUUM {}", word.value.to_ascii_uppercase()));
                },
                _ if word.value.eq_ignore_ascii_case("analyse") => options.analyze = true,
                _ => break,
            }
            parser.next_token();
        }
    }
    let tables = if matches!(parser.peek_token().token, Token::EOF | Token::SemiColon) {
        Vec::new()
    } else {
        parser
            .parse_comma_separated(|p| {
                let name = p.parse_object_name(false)?;
                let columns = if p.consume_token(&Token::LParen) {
                    let columns = p.parse_comma_separated(Parser::parse_identifier)?;
                    p.expect_token(&Token::RParen)?;
                    columns
                } else {
                    Vec::new()
                };
                Ok((name, columns))
            })
            .map_err(syntax)?
    };
    expect_statement_end(&mut parser)?;
    let tables = tables
        .into_iter()
        .map(|(name, columns)| {
            let (schema, name) = table_ref_name(&name)?;
            Ok(ast::VacuumTable {
                schema,
                name,
                columns: columns.iter().map(fold_ident).collect(),
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    if !options.analyze && tables.iter().any(|t| !t.columns.is_empty()) {
        return unsupported("a VACUUM column list without the ANALYZE option");
    }
    Ok(ast::Statement::Vacuum { options, tables })
}

/// The boolean value given to the parenthesized `VACUUM` option `option`.
fn vacuum_option_value(option: &str, value: &Token) -> Result<bool, Error> {
    let text = match value {
        Token::Word(w) => w.value.to_ascii_lowercase(),
        Token::Number(n, _) => n.clone(),
        Token::SingleQuotedString(s) => s.to_ascii_lowercase(),
        _ => String::new(),
    };
    match text.as_str() {
        "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        _ => Err(Error::InvalidParameterValue(format!(
            "VACUUM option {} requires a Boolean value",
            option.to_ascii_uppercase()
        ))),
    }
}

/// Recognize `REINDEX { INDEX | TABLE | SCHEMA | DATABASE | SYSTEM } [CONCURRENTLY] name` (with an
/// optional leading `( ... )` option list). sqlparser does not model `REINDEX` as a statement, so,
/// like `VACUUM`, it is recognized here before the generic parser. Requires a target after the
/// keyword so a bare `REINDEX` or a glued token like `reindexes` is not mistaken for it (those fall
/// through to the generic parser, which rejects them); a name may be schema-qualified and quoted.
fn recognize_reindex(sql: &str) -> Option<ast::Statement> {
    let trimmed = sql.trim().trim_end_matches(';');
    let after = trimmed
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("reindex"))
        .and_then(|_| trimmed.get(7..))?;
    // `reindex` must be a whole word (the next char is a space or `(`), followed by a target.
    if !(after.starts_with(' ') || after.starts_with('(')) || after.trim().is_empty() {
        return None;
    }
    let mut rest = after.trim_start();
    // A leading `( option, ... )` list.
    if let Some(inner) = rest.strip_prefix('(') {
        let close = inner.find(')')?;
        rest = inner.get(close + 1..)?.trim_start();
    }
    let (kind, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let mut tail = tail.trim();
    if let Some(after_concurrently) = tail
        .get(..12)
        .filter(|w| w.eq_ignore_ascii_case("concurrently"))
        .and_then(|_| tail.get(12..))
        && (after_concurrently.is_empty() || after_concurrently.starts_with(char::is_whitespace))
    {
        tail = after_concurrently.trim();
    }
    let target = if kind.eq_ignore_ascii_case("index") {
        let (schema, name) = reindex_name(tail)?;
        ast::ReindexTarget::Index { schema, name }
    } else if kind.eq_ignore_ascii_case("table") {
        let (schema, name) = reindex_name(tail)?;
        ast::ReindexTarget::Table { schema, name }
    } else if kind.eq_ignore_ascii_case("schema") {
        let (None, name) = reindex_name(tail)? else {
            return None;
        };
        ast::ReindexTarget::Schema(name)
    } else if kind.eq_ignore_ascii_case("database") || kind.eq_ignore_ascii_case("system") {
        if tail.is_empty() {
            ast::ReindexTarget::Database(None)
        } else {
            let (None, name) = reindex_name(tail)? else {
                return None;
            };
            ast::ReindexTarget::Database(Some(name))
        }
    } else {
        return None;
    };
    Some(ast::Statement::Reindex(target))
}

/// A `REINDEX` target name, `[schema.]name`, each part optionally double-quoted (a quoted part
/// keeps its case and may hold a dot; an unquoted one is folded to lower case).
fn reindex_name(text: &str) -> Option<(Option<String>, String)> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            },
            '"' => quoted = !quoted,
            '.' if !quoted => parts.push(std::mem::take(&mut current)),
            c if c.is_whitespace() && !quoted => return None,
            c if quoted => current.push(c),
            c => current.push(c.to_ascii_lowercase()),
        }
    }
    if quoted || current.is_empty() {
        return None;
    }
    parts.push(current);
    match parts.as_slice() {
        [name] => Some((None, name.clone())),
        [schema, name] => Some((Some(schema.clone()), name.clone())),
        _ => None,
    }
}

/// Recognize `CLUSTER [VERBOSE] [table [USING index]]` (all forms, incl. the bare recluster-all) and
/// accept it as a no-op. sqlparser does not model `CLUSTER` as a statement, so — like `REINDEX` — it
/// is recognized here before the generic parser.
///
/// `CLUSTER` physically reorders a heap; NusaDB has no user-visible physical row order to change, so
/// there is nothing to do — accepting rather than rejecting keeps migration tools working. A glued
/// token like `clustered` is not mistaken for it (the keyword must be a whole word, or the whole
/// statement for the bare form).
fn recognize_cluster(sql: &str) -> Option<ast::Statement> {
    let trimmed = sql.trim().trim_end_matches(';').trim_end();
    // Bare `CLUSTER` — recluster every previously-clustered table (a no-op here).
    if trimmed.eq_ignore_ascii_case("cluster") {
        return Some(ast::Statement::Cluster);
    }
    // `CLUSTER <args>`: `cluster` must be a whole word followed by more text.
    let after = trimmed
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("cluster"))
        .and_then(|_| trimmed.get(7..))?;
    (after.starts_with(' ') || after.starts_with('(')).then_some(ast::Statement::Cluster)
}

/// Recognize a bare `CHECKPOINT` (optionally trailing `;`/whitespace). `sqlparser` does not model
/// it as a statement, so — like `VACUUM`/`REINDEX` — it is recognized here before the generic
/// parser. It takes no arguments: anything after the keyword (other than whitespace or `;`) falls
/// through to the generic parser, which rejects it, so a glued token like `checkpoints` is not
/// mistaken for it.
fn recognize_checkpoint(sql: &str) -> Option<ast::Statement> {
    let trimmed = sql.trim().trim_end_matches(';').trim_end();
    if trimmed.eq_ignore_ascii_case("checkpoint") {
        Some(ast::Statement::Checkpoint)
    } else {
        None
    }
}

/// Recognize the two-phase commit statements: `PREPARE TRANSACTION 'gid'`, `COMMIT PREPARED 'gid'`
/// and `ROLLBACK PREPARED 'gid'`, keywords in any case, the identifier a single-quoted string
/// literal (`''` for a quote inside it). `PREPARE TRANSACTION` followed by anything but a literal is
/// left alone, so a prepared statement that happens to be named `transaction` still parses as one;
/// a `COMMIT PREPARED` / `ROLLBACK PREPARED` without a literal is a syntax error.
fn recognize_two_phase(sql: &str) -> Option<Result<ast::Statement, Error>> {
    // Comments are already blanked to spaces, so the words are split on runs of whitespace.
    let trimmed = sql.trim().trim_end_matches(';').trim_end();
    let (first, rest) = trimmed.split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let (second, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let tail = tail.trim();
    let kind = if first.eq_ignore_ascii_case("prepare")
        && second.eq_ignore_ascii_case("transaction")
    {
        0
    } else if first.eq_ignore_ascii_case("commit") && second.eq_ignore_ascii_case("prepared") {
        1
    } else if first.eq_ignore_ascii_case("rollback") && second.eq_ignore_ascii_case("prepared") {
        2
    } else {
        return None;
    };
    let gid = match parse_notify_payload(tail) {
        Some(gid) => gid,
        // Not a literal: `PREPARE transaction AS ...` is an ordinary prepared statement.
        None if kind == 0 => return None,
        None => {
            return Some(Err(Error::Syntax(format!(
                "{} {} expects a transaction identifier as a string literal",
                first.to_ascii_uppercase(),
                second.to_ascii_uppercase()
            ))));
        },
    };
    Some(Ok(match kind {
        0 => ast::Statement::PrepareTransaction(gid),
        1 => ast::Statement::CommitPrepared(gid),
        _ => ast::Statement::RollbackPrepared(gid),
    }))
}

/// Recognize `LOCK [TABLE] name [, ...] [IN {ACCESS SHARE | ACCESS EXCLUSIVE} MODE]`.
///
/// sqlparser 0.51 only models the `LOCK TABLES t READ|WRITE` form, not the `IN <mode> MODE` form
/// NusaDB's lock manager speaks, so this is recognized here (like `VACUUM`/`COMMENT`).
/// Returns `Some(Err(..))` for a recognized-but-malformed statement, `None` for anything that is not
/// a `LOCK` statement (so the generic parser still sees the `LOCK TABLES` form).
fn recognize_lock_table(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim();
    if !trimmed
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("lock"))
    {
        return None;
    }
    // Keep commas as their own tokens; keywords are matched case-insensitively and table names are
    // case-folded (NusaDB's unquoted-identifier rule). Quoted identifiers are not handled here.
    let body = trimmed.trim_end_matches(';');
    let spaced = body.replace(',', " , ");
    let mut tokens = spaced.split_whitespace().peekable();

    if !tokens
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("lock"))
    {
        return None;
    }
    if tokens
        .peek()
        .is_some_and(|w| w.eq_ignore_ascii_case("table"))
    {
        tokens.next();
    }

    // Table list: name [, name]* until `IN` or end.
    let mut tables: Vec<String> = Vec::new();
    loop {
        let Some(name) = tokens.next() else {
            return Some(Err(Error::Syntax(
                "LOCK TABLE requires a table name".to_owned(),
            )));
        };
        let folded = fold_lock_table_name(name)?;
        tables.push(folded);
        match tokens.peek() {
            Some(&",") => {
                tokens.next();
            },
            Some(w) if w.eq_ignore_ascii_case("in") => break,
            None => break,
            _ => return None, // an unsupported trailer (e.g. NOWAIT) — leave it to the generic parser
        }
    }

    // Optional `IN <mode> MODE`; absent → ACCESS EXCLUSIVE (the conventional default).
    let mode = if tokens.peek().is_some_and(|w| w.eq_ignore_ascii_case("in")) {
        tokens.next();
        let mut words: Vec<String> = Vec::new();
        loop {
            let Some(w) = tokens.next() else {
                return Some(Err(Error::Syntax(
                    "LOCK TABLE ... IN <mode> MODE: missing MODE keyword".to_owned(),
                )));
            };
            if w.eq_ignore_ascii_case("mode") {
                break;
            }
            words.push(w.to_ascii_lowercase());
        }
        match words.join(" ").as_str() {
            "access share" => ast::LockMode::AccessShare,
            "access exclusive" => ast::LockMode::AccessExclusive,
            other => {
                return Some(Err(Error::Unsupported(format!(
                    "LOCK TABLE mode `{other}` is not supported; use ACCESS SHARE or ACCESS EXCLUSIVE"
                ))));
            },
        }
    } else {
        ast::LockMode::default()
    };

    if tokens.next().is_some() {
        return None; // trailing tokens after MODE (e.g. NOWAIT) — not supported here
    }
    Some(Ok(ast::Statement::LockTable { tables, mode }))
}

/// Validate a `LOCK TABLE` name token as a plain (optionally schema-qualified) identifier and fold it
/// to lowercase. Returns `None` for a quoted or otherwise non-plain token, so the caller defers to
/// the generic parser rather than mis-parsing it.
fn fold_lock_table_name(token: &str) -> Option<String> {
    if token == "," || token.is_empty() {
        return None;
    }
    for part in token.split('.') {
        let mut chars = part.chars();
        let first = chars.next()?;
        if !(first.is_ascii_alphabetic() || first == '_') {
            return None;
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') {
            return None;
        }
    }
    Some(token.to_ascii_lowercase())
}

/// Fold a LISTEN/NOTIFY channel name: a bare identifier is lowercased (NusaDB's unquoted rule) and a
/// double-quoted identifier is taken verbatim with `""` unescaped (so `"MyChan"` keeps its case and
/// may contain spaces). Returns `None` for anything that is not a single valid channel name.
fn fold_channel_name(token: &str) -> Option<String> {
    if let Some(rest) = token.strip_prefix('"') {
        // A quoted identifier: the last char must be the closing quote, and any interior `"` must be
        // doubled (`""`). Reject an unbalanced or prematurely-closed quote.
        let inner = rest.strip_suffix('"')?;
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    out.push('"');
                } else {
                    return None; // a lone interior quote closes the identifier early
                }
            } else {
                out.push(c);
            }
        }
        if out.is_empty() {
            return None;
        }
        return Some(out);
    }
    let mut chars = token.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') {
        return None;
    }
    Some(token.to_ascii_lowercase())
}

/// The channel text after a `LISTEN`/`UNLISTEN`/`NOTIFY` keyword: the input trimmed, with a trailing
/// `;` removed and re-trimmed. Returns `None` (via the caller's `?`) only for the empty tail.
fn stmt_tail<'a>(sql: &'a str, keyword: &str) -> Option<&'a str> {
    let trimmed = sql.trim();
    // Whole-word guard: the first word must be exactly the keyword (case-insensitively), so an
    // identifier merely starting with it (e.g. `listener`) is not mistaken for the statement.
    let rest = trimmed.get(..keyword.len())?;
    if !rest.eq_ignore_ascii_case(keyword) {
        return None;
    }
    let after = &trimmed[keyword.len()..];
    // The next char must end the word (space) or the statement (`;`/end) — else it is a longer token.
    if !after.is_empty() && !after.starts_with(|c: char| c.is_whitespace() || c == ';') {
        return None;
    }
    Some(after.trim().trim_end_matches(';').trim())
}

/// Recognize `LISTEN channel` (async pub/sub). The channel is a folded identifier; the server owns
/// the registry and intercepts this before the SQL engine.
fn recognize_listen(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let tail = stmt_tail(sql, "listen")?;
    if tail.is_empty() {
        return Some(unsupported("LISTEN requires a channel name"));
    }
    Some(
        fold_channel_name(tail)
            .map(ast::Statement::Listen)
            .ok_or_else(|| Error::Syntax(format!("invalid LISTEN channel: {tail}"))),
    )
}

/// Recognize `UNLISTEN channel` and `UNLISTEN *` (stop listening on one channel or all).
fn recognize_unlisten(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let tail = stmt_tail(sql, "unlisten")?;
    if tail.is_empty() {
        return Some(unsupported("UNLISTEN requires a channel name or *"));
    }
    if tail == "*" {
        return Some(Ok(ast::Statement::Unlisten(None)));
    }
    Some(
        fold_channel_name(tail)
            .map(|channel| ast::Statement::Unlisten(Some(channel)))
            .ok_or_else(|| Error::Syntax(format!("invalid UNLISTEN channel: {tail}"))),
    )
}

/// Recognize `NOTIFY channel [, 'payload']` (send a notification). The optional payload is a
/// single-quoted string literal with `''` unescaped to `'`.
fn recognize_notify(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let tail = stmt_tail(sql, "notify")?;
    if tail.is_empty() {
        return Some(unsupported("NOTIFY requires a channel name"));
    }
    // Split the channel from an optional `, 'payload'`. The channel is a bare identifier (no comma),
    // so the first comma separates it from the payload; a quoted channel with an interior comma is
    // not supported (a rare edge — the payload form covers the common case).
    let (chan_tok, payload) = match tail.split_once(',') {
        Some((chan, rest)) => {
            let literal = rest.trim();
            let Some(payload) = parse_notify_payload(literal) else {
                return Some(Err(Error::Syntax(format!(
                    "NOTIFY payload must be a string literal: {literal}"
                ))));
            };
            (chan.trim(), Some(payload))
        },
        None => (tail, None),
    };
    Some(
        fold_channel_name(chan_tok)
            .map(|channel| ast::Statement::Notify { channel, payload })
            .ok_or_else(|| Error::Syntax(format!("invalid NOTIFY channel: {chan_tok}"))),
    )
}

/// Parse a single-quoted SQL string literal into its value, unescaping doubled quotes (`''` -> `'`).
/// Returns `None` if the text is not a well-formed `'...'` literal.
fn parse_notify_payload(literal: &str) -> Option<String> {
    let inner = literal.strip_prefix('\'')?.strip_suffix('\'')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                out.push('\'');
            } else {
                return None; // a lone interior quote closes the literal early
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// Recognize `RESET <name>`, which the generic tokenizer does not model as a statement.
/// Modelled as a [`ast::SetVariable`] with `value: None` (reset to default). The first-word
/// guard allocates nothing; only a `RESET …` input reaches the splitting path.
fn recognize_reset(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim();
    if !trimmed
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("reset"))
    {
        return None;
    }
    let mut words = trimmed.trim_end_matches(';').split_whitespace();
    let first = words.next()?;
    if !first.eq_ignore_ascii_case("reset") {
        return None; // e.g. an identifier merely starting with "reset"
    }
    let Some(mut name) = words.next() else {
        return Some(unsupported("RESET requires a variable name"));
    };
    // `RESET TIME ZONE` is `RESET timezone`, as `SET TIME ZONE` is `SET timezone`.
    let mut rest = words.clone();
    if name.eq_ignore_ascii_case("time")
        && rest.next().is_some_and(|w| w.eq_ignore_ascii_case("zone"))
    {
        name = "timezone";
        words = rest;
    }
    if words.next().is_some() {
        return Some(unsupported("RESET takes a single variable name"));
    }
    Some(Ok(ast::Statement::SetVariable(ast::SetVariable {
        name: name.to_ascii_lowercase(),
        value: None,
        local: false,
    })))
}

/// Recognize `REFRESH MATERIALIZED VIEW [CONCURRENTLY] <name> [WITH [NO] DATA]`, which the generic
/// parser does not take. The name is read by the generic tokenizer, so it may be schema-qualified
/// and either part quoted (`public."mv"`), folded like any identifier. `WITH DATA` is the default
/// and accepted; `CONCURRENTLY` and `WITH NO DATA` are refused as unsupported. Any other statement
/// falls through (`None`).
fn recognize_refresh(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim();
    let first = trimmed
        .split(|c: char| c.is_whitespace() || c == ';')
        .next()?;
    if !first.eq_ignore_ascii_case("refresh") {
        return None; // e.g. an identifier merely starting with "refresh"
    }
    let syntax = |e: sqlparser::parser::ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let parsed = (|| {
        let mut parser = Parser::new(&dialect)
            .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
            .try_with_sql(trimmed)
            .map_err(syntax)?;
        parser.expect_keyword(Keyword::REFRESH).map_err(syntax)?;
        if !parser.parse_keywords(&[Keyword::MATERIALIZED, Keyword::VIEW]) {
            return unsupported("REFRESH must be `REFRESH MATERIALIZED VIEW <name>`");
        }
        if parser.parse_keyword(Keyword::CONCURRENTLY) {
            return unsupported("REFRESH MATERIALIZED VIEW CONCURRENTLY");
        }
        let object = parser.parse_object_name(false).map_err(syntax)?;
        if parser.parse_keyword(Keyword::WITH) {
            if parser.parse_keywords(&[Keyword::NO, Keyword::DATA]) {
                return unsupported("REFRESH MATERIALIZED VIEW ... WITH NO DATA");
            }
            parser.expect_keyword(Keyword::DATA).map_err(syntax)?;
        }
        expect_statement_end(&mut parser)?;
        let (schema, name) = table_ref_name(&object)?;
        Ok(ast::Statement::RefreshMaterializedView { schema, name })
    })();
    Some(parsed)
}

/// Recognize `ALTER MATERIALIZED VIEW [IF EXISTS] <name> RENAME TO <new>`, which the generic parser
/// does not take. A materialized view's backing store is a table of the default schema, so this is
/// the table rename of [`ast::AlterTableAction::RenameTable`], marked as naming a materialized view.
/// `OWNER TO` is recognized before this; any other `ALTER MATERIALIZED VIEW` action is refused as
/// unsupported. Any other statement falls through (`None`).
fn recognize_rename_matview(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim();
    if !starts_with_three(trimmed, "alter", "materialized", "view") {
        return None;
    }
    let syntax = |e: sqlparser::parser::ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let parsed = (|| {
        let mut parser = Parser::new(&dialect)
            .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
            .try_with_sql(trimmed)
            .map_err(syntax)?;
        parser
            .expect_keywords(&[Keyword::ALTER, Keyword::MATERIALIZED, Keyword::VIEW])
            .map_err(syntax)?;
        let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
        let object = parser.parse_object_name(false).map_err(syntax)?;
        if !parser.parse_keywords(&[Keyword::RENAME, Keyword::TO]) {
            return unsupported("ALTER MATERIALIZED VIEW supports only RENAME TO and OWNER TO");
        }
        let new_name = parser.parse_object_name(false).map_err(syntax)?;
        expect_statement_end(&mut parser)?;
        let (schema, name) = table_ref_name(&object)?;
        Ok(ast::Statement::AlterTable(ast::AlterTable {
            schema,
            name,
            if_exists,
            action: ast::AlterTableAction::RenameTable {
                name: object_name(&new_name)?,
                written: ast::RenamedAs::MaterializedView,
            },
        }))
    })();
    Some(parsed)
}

/// Recognize `ALTER VIEW | SEQUENCE | INDEX [IF EXISTS] <name> RENAME TO <new>`, a rename of the
/// relation of [`ast::AlterTableAction::RenameTable`] written as that statement. The statement is
/// claimed only when `RENAME` follows the name, so the other actions of these statements reach
/// their own parsers. The new name is one identifier: a relation keeps its schema. `ALTER VIEW ...
/// RENAME [COLUMN] a TO b` is refused as unsupported.
fn recognize_rename_relation(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim();
    let mut words = trimmed.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("alter") {
        return None;
    }
    let written = match words.next()?.to_ascii_lowercase().as_str() {
        "view" => ast::RenamedAs::View,
        "sequence" => ast::RenamedAs::Sequence,
        "index" => ast::RenamedAs::Index,
        _ => return None,
    };
    let syntax = |e: sqlparser::parser::ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(trimmed)
        .ok()?;
    parser.expect_keyword(Keyword::ALTER).ok()?;
    parser
        .expect_one_of_keywords(&[Keyword::VIEW, Keyword::SEQUENCE, Keyword::INDEX])
        .ok()?;
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let object = parser.parse_object_name(false).ok()?;
    if !parser.parse_keyword(Keyword::RENAME) {
        return None;
    }
    let parsed = (|| {
        if !parser.parse_keyword(Keyword::TO) {
            // `RENAME [COLUMN] a TO b` renames a column of a view.
            if written == ast::RenamedAs::View
                && !matches!(parser.peek_token().token, Token::EOF | Token::SemiColon)
            {
                return unsupported("ALTER VIEW ... RENAME COLUMN");
            }
            parser.expect_keyword(Keyword::TO).map_err(syntax)?;
        }
        let new_name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
        expect_statement_end(&mut parser)?;
        let (schema, name) = table_ref_name(&object)?;
        Ok(ast::Statement::AlterTable(ast::AlterTable {
            schema,
            name,
            if_exists,
            action: ast::AlterTableAction::RenameTable {
                name: new_name,
                written,
            },
        }))
    })();
    Some(parsed)
}

/// Recognize `ALTER VIEW [IF EXISTS] <name> SET (option [= value] [, ...])` and `ALTER VIEW [IF
/// EXISTS] <name> RESET (option [, ...])`. The one option of a plain view is `security_invoker`;
/// `RESET` sets it back to `false`. Claimed only when `SET` or `RESET` follows the name.
fn recognize_alter_view_options(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim();
    let mut words = trimmed.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("alter") || !words.next()?.eq_ignore_ascii_case("view") {
        return None;
    }
    let syntax = |e: sqlparser::parser::ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(trimmed)
        .ok()?;
    parser
        .expect_keywords(&[Keyword::ALTER, Keyword::VIEW])
        .ok()?;
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let object = parser.parse_object_name(false).ok()?;
    let reset = match parser.parse_one_of_keywords(&[Keyword::SET, Keyword::RESET]) {
        Some(Keyword::SET) => false,
        Some(Keyword::RESET) => true,
        _ => return None,
    };
    let parsed = (|| {
        parser.expect_token(&Token::LParen).map_err(syntax)?;
        // `SET` may name the option once; `RESET` it any number of times.
        let mut named = false;
        let security_invoker = loop {
            let key = fold_ident(&parser.parse_identifier().map_err(syntax)?);
            let value = if !reset && parser.consume_token(&Token::Eq) {
                Some(parser.parse_expr().map_err(syntax)?)
            } else {
                None
            };
            if !key.eq_ignore_ascii_case("security_invoker") {
                return unsupported(&format!(
                    "ALTER VIEW ... {} ({key}); the only option of a view is `security_invoker`",
                    if reset { "RESET" } else { "SET" }
                ));
            }
            let on = !reset && boolean_option("security_invoker", value.as_ref())?;
            if !reset && std::mem::replace(&mut named, true) {
                return Err(ddl::repeated_option("security_invoker"));
            }
            if !parser.consume_token(&Token::Comma) {
                break on;
            }
        };
        parser.expect_token(&Token::RParen).map_err(syntax)?;
        expect_statement_end(&mut parser)?;
        let (schema, name) = table_ref_name(&object)?;
        Ok(ast::Statement::AlterViewSecurity(ast::AlterViewSecurity {
            schema,
            name,
            if_exists,
            security_invoker,
        }))
    })();
    Some(parsed)
}

/// Recognize `DROP MATERIALIZED VIEW [IF EXISTS] <name> [, ...] [CASCADE | RESTRICT]`; sqlparser
/// 0.51 has no `MATERIALIZED` object kind, so it rejects this spelling after `DROP`. A materialized
/// view's backing store is an ordinary table, so this routes to the same [`ast::DropView`] the
/// generic `DROP VIEW` produces; a list of names becomes an [`ast::Statement::Batch`] of drops, one
/// per name in order, as `DROP VIEW a, b` does. Returns `None` for any other statement (including
/// plain `DROP VIEW`) so it falls through.
fn recognize_drop_matview(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim();
    let mut words = trimmed.trim_end_matches(';').split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("drop") {
        return None;
    }
    // Only intercept the MATERIALIZED form; `DROP VIEW`/`DROP TABLE`/... fall through.
    if !words
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("materialized"))
    {
        return None;
    }
    if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("view")) {
        return Some(unsupported(
            "DROP MATERIALIZED must be `DROP MATERIALIZED VIEW <name>`",
        ));
    }
    // The name is read by the generic tokenizer, so a qualifier and a quoted name holding a dot
    // stay apart.
    let syntax = |e: sqlparser::parser::ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let parsed = (|| {
        let mut parser = Parser::new(&dialect)
            .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
            .try_with_sql(trimmed)
            .map_err(syntax)?;
        parser
            .expect_keywords(&[Keyword::DROP, Keyword::MATERIALIZED, Keyword::VIEW])
            .map_err(syntax)?;
        let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
        let objects = parser
            .parse_comma_separated(|p| p.parse_object_name(false))
            .map_err(syntax)?;
        let cascade = parser.parse_keyword(Keyword::CASCADE);
        if !cascade {
            let _ = parser.parse_keyword(Keyword::RESTRICT);
        }
        expect_statement_end(&mut parser)?;
        let mut drops = objects
            .iter()
            .map(|object| {
                let (schema, name) = table_ref_name(object)?;
                Ok(ast::Statement::DropView(ast::DropView {
                    schema,
                    name,
                    if_exists,
                    materialized: true,
                    cascade,
                }))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(match drops.len() {
            1 => drops.remove(0),
            _ => ast::Statement::Batch(drops),
        })
    })();
    Some(parsed)
}

/// Recognize `ALTER TABLE [IF EXISTS] parent {ATTACH|DETACH} PARTITION child [FOR VALUES <bound>]`.
/// sqlparser cannot parse the `FOR VALUES` bound tail of `ATTACH PARTITION`, so drive the whole form
/// here; every other `ALTER TABLE` action falls through to the generic parser (this returns `None`).
fn recognize_alter_partition(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    if !starts_with_two(trimmed, "alter", "table") {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    let attach = low.contains(" attach partition ");
    let detach = low.contains(" detach partition ");
    // Only intercept the ATTACH/DETACH PARTITION forms.
    if !attach && !detach {
        return None;
    }
    Some(parse_alter_partition(trimmed, attach))
}

/// Parse a recognized `ALTER TABLE ... {ATTACH|DETACH} PARTITION ...`. The head (up to the partition
/// name) is whitespace-delimited identifiers; for `ATTACH` the bound tail (`FOR VALUES <...>` or the
/// bare `DEFAULT`) is parsed by re-parsing a synthetic `CREATE TABLE child PARTITION OF parent <tail>`,
/// reusing the existing partition-bound grammar and its validation.
fn parse_alter_partition(trimmed: &str, attach: bool) -> Result<ast::Statement, Error> {
    let low = trimmed.to_ascii_lowercase();
    // Split the head (identifiers only, no parens) from the bound tail (`ATTACH` only). The tail is
    // either a `FOR VALUES <...>` clause or the bare `DEFAULT` keyword.
    let (head, bound_tail) = if attach {
        if let Some(fv) = low.find(" for values") {
            (&trimmed[..fv], Some(trimmed[fv + 1..].to_owned()))
        } else if let Some(d) = low
            .rfind(" default")
            .filter(|&d| low[d + 1..].trim() == "default")
        {
            (&trimmed[..d], Some("DEFAULT".to_owned()))
        } else {
            return unsupported(
                "ATTACH PARTITION requires a `FOR VALUES <bound>` clause or `DEFAULT`",
            );
        }
    } else {
        (trimmed, None)
    };
    let mut words = head.split_whitespace();
    words.next(); // ALTER
    words.next(); // TABLE
    let mut rest: Vec<&str> = words.collect();
    let if_exists = matches!(
        rest.as_slice(),
        [a, b, ..] if a.eq_ignore_ascii_case("if") && b.eq_ignore_ascii_case("exists")
    );
    if if_exists {
        rest.drain(..2);
    }
    let keyword = if attach { "attach" } else { "detach" };
    let [parent_raw, akw, pkw, child_raw] = rest.as_slice() else {
        return unsupported(
            "ALTER TABLE ... {ATTACH|DETACH} PARTITION requires `<parent> {ATTACH|DETACH} PARTITION \
             <partition>`",
        );
    };
    if !akw.eq_ignore_ascii_case(keyword) || !pkw.eq_ignore_ascii_case("partition") {
        return unsupported("malformed ALTER TABLE ... {ATTACH|DETACH} PARTITION");
    }
    let (schema, name) = fold_table_ref_str(parent_raw);
    // The child may live in another schema (`ATTACH PARTITION app.p ...`); split its qualifier.
    let (partition_schema, partition) = fold_table_ref_str(child_raw);
    let action = if attach {
        let bound =
            parse_partition_bound_tail(child_raw, parent_raw, &bound_tail.unwrap_or_default())?;
        ast::AlterTableAction::AttachPartition {
            partition_schema,
            partition,
            bound,
        }
    } else {
        ast::AlterTableAction::DetachPartition {
            partition_schema,
            partition,
        }
    };
    Ok(ast::Statement::AlterTable(ast::AlterTable {
        schema,
        name,
        if_exists,
        action,
    }))
}

/// Parse an `ATTACH PARTITION` bound by re-parsing a synthetic `CREATE TABLE child PARTITION OF parent
/// <tail>` (the `<tail>` is the `FOR VALUES ...` clause), then lifting its partition bound. Reuses the
/// exact bound grammar and validation the `PARTITION OF` form already has.
fn parse_partition_bound_tail(
    child_raw: &str,
    parent_raw: &str,
    bound_tail: &str,
) -> Result<ast::PartitionBound, Error> {
    let synth = format!("CREATE TABLE {child_raw} PARTITION OF {parent_raw} {bound_tail}");
    match parse(&synth)? {
        ast::Statement::CreateTable(ct) => ct.partition_of.map(|po| po.bound).ok_or_else(|| {
            Error::Unsupported("ATTACH PARTITION requires a `FOR VALUES <bound>` clause".to_owned())
        }),
        _ => unsupported("malformed ATTACH PARTITION bound"),
    }
}

/// Fold a bare identifier written in SQL: unquote a `"Quoted"` name (case preserved), else lowercase.
fn fold_ident_str(raw: &str) -> String {
    let raw = raw.trim();
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        raw[1..raw.len() - 1].to_owned()
    } else {
        raw.to_ascii_lowercase()
    }
}

/// Fold a table reference into `(schema, name)`: `schema.name` splits on the dot (each part folded),
/// a bare name yields `(None, name)`. A dot inside a quoted identifier is not handled (a documented
/// limitation shared with the rest of the partition surface, which uses bare names).
fn fold_table_ref_str(raw: &str) -> (Option<String>, String) {
    match raw.split_once('.') {
        Some((schema, name)) if !schema.contains('"') && !name.contains('"') => {
            (Some(fold_ident_str(schema)), fold_ident_str(name))
        },
        _ => (None, fold_ident_str(raw)),
    }
}

/// The text after a leading `ABORT` keyword of `sql`, or `None` when `sql` does not begin with it.
fn abort_tail(sql: &str) -> Option<&str> {
    let trimmed = sql.trim_start();
    let head = trimmed.get(..5)?;
    let rest = trimmed.get(5..)?;
    (head.eq_ignore_ascii_case("abort")
        && rest
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || c == ';'))
    .then_some(rest)
}

/// True when `sql` begins with the two given keywords (case-insensitive), the cheap guard the policy
/// recognizers use before any allocation.
fn starts_with_two(sql: &str, first: &str, second: &str) -> bool {
    let mut words = sql.split_whitespace();
    words.next().is_some_and(|w| w.eq_ignore_ascii_case(first))
        && words.next().is_some_and(|w| w.eq_ignore_ascii_case(second))
}

/// Whether `sql`'s first three whitespace-delimited words match `first`/`second`/`third`
/// (case-insensitive) — for custom-recognized statements whose lead is three keywords (e.g.
/// `FIX DROP DATABASE`).
fn starts_with_three(sql: &str, first: &str, second: &str, third: &str) -> bool {
    let mut words = sql.split_whitespace();
    words.next().is_some_and(|w| w.eq_ignore_ascii_case(first))
        && words.next().is_some_and(|w| w.eq_ignore_ascii_case(second))
        && words.next().is_some_and(|w| w.eq_ignore_ascii_case(third))
}

/// Recognize `CREATE POLICY ...`. sqlparser 0.51 does not model RLS policies, so it would
/// reject the statement; drive its parser primitives ourselves instead.
fn recognize_create_policy(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "create", "policy").then(|| parse_create_policy(sql))
}

/// Recognize `DROP POLICY [IF EXISTS] name ON table`.
fn recognize_drop_policy(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "drop", "policy").then(|| parse_drop_policy(sql))
}

/// Recognize `ALTER POLICY ...` and hand it to [`parse_alter_policy`]; `None` otherwise.
fn recognize_alter_policy(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "alter", "policy").then(|| parse_alter_policy(sql))
}

/// Parse `( <expr> )` via sqlparser and render the predicate back to canonical SQL text, so a policy
/// can be re-analyzed against its table at query time.
fn parse_parenthesized_predicate(parser: &mut Parser) -> Result<String, Error> {
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;
    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    parser.expect_token(&Token::LParen).map_err(syntax)?;
    let expr = parser.parse_expr().map_err(syntax)?;
    parser.expect_token(&Token::RParen).map_err(syntax)?;
    Ok(expr.to_string())
}

/// Reject any trailing content after a manually-driven statement (matching the single-statement
/// contract of [`parse`]). A trailing `;` is allowed.
fn expect_statement_end(parser: &mut Parser) -> Result<(), Error> {
    use sqlparser::tokenizer::Token;
    loop {
        match parser.next_token().token {
            Token::EOF => return Ok(()),
            Token::SemiColon => {},
            other => return Err(Error::Syntax(format!("unexpected trailing token: {other}"))),
        }
    }
}

/// Drive `CREATE POLICY name ON table [AS { PERMISSIVE | RESTRICTIVE }] [FOR cmd] [TO role[, ...]]
/// [USING (expr)] [WITH CHECK (expr)]`. `AS` defaults to `PERMISSIVE`. The predicates are
/// captured as canonical SQL text and re-analyzed against the table by the analyzer/enforcer.
fn parse_create_policy(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::CREATE).map_err(syntax)?;
    parser.expect_keyword(Keyword::POLICY).map_err(syntax)?;
    let name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
    parser.expect_keyword(Keyword::ON).map_err(syntax)?;
    let (schema, table) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;

    // `AS PERMISSIVE | AS RESTRICTIVE` (PERMISSIVE/RESTRICTIVE are not sqlparser keywords, so they
    // arrive as identifiers); the default when `AS` is omitted is PERMISSIVE.
    let permissive = if parser.parse_keyword(Keyword::AS) {
        let kind = fold_ident(&parser.parse_identifier().map_err(syntax)?);
        match kind.as_str() {
            "permissive" => true,
            "restrictive" => false,
            _ => return unsupported("CREATE POLICY AS expects PERMISSIVE or RESTRICTIVE"),
        }
    } else {
        true
    };

    let command = if parser.parse_keyword(Keyword::FOR) {
        match parser.parse_one_of_keywords(&[
            Keyword::ALL,
            Keyword::SELECT,
            Keyword::INSERT,
            Keyword::UPDATE,
            Keyword::DELETE,
        ]) {
            Some(Keyword::ALL) => ast::PolicyCommand::All,
            Some(Keyword::SELECT) => ast::PolicyCommand::Select,
            Some(Keyword::INSERT) => ast::PolicyCommand::Insert,
            Some(Keyword::UPDATE) => ast::PolicyCommand::Update,
            Some(Keyword::DELETE) => ast::PolicyCommand::Delete,
            _ => {
                return unsupported(
                    "CREATE POLICY FOR expects ALL, SELECT, INSERT, UPDATE, or DELETE",
                );
            },
        }
    } else {
        ast::PolicyCommand::All
    };

    let roles = if parser.parse_keyword(Keyword::TO) {
        parser
            .parse_comma_separated(Parser::parse_identifier)
            .map_err(syntax)?
            .iter()
            .map(fold_ident)
            .collect()
    } else {
        Vec::new()
    };

    let using = if parser.parse_keyword(Keyword::USING) {
        Some(parse_parenthesized_predicate(&mut parser)?)
    } else {
        None
    };
    let check = if parser.parse_keywords(&[Keyword::WITH, Keyword::CHECK]) {
        Some(parse_parenthesized_predicate(&mut parser)?)
    } else {
        None
    };
    if using.is_none() && check.is_none() {
        return unsupported("CREATE POLICY requires a USING and/or WITH CHECK clause");
    }

    expect_statement_end(&mut parser)?;
    Ok(ast::Statement::CreatePolicy(ast::CreatePolicy {
        name,
        schema,
        table,
        permissive,
        command,
        roles,
        using,
        check,
    }))
}

/// Drive `DROP POLICY [IF EXISTS] name ON table`.
fn parse_drop_policy(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::DROP).map_err(syntax)?;
    parser.expect_keyword(Keyword::POLICY).map_err(syntax)?;
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
    parser.expect_keyword(Keyword::ON).map_err(syntax)?;
    let (schema, table) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
    expect_statement_end(&mut parser)?;
    Ok(ast::Statement::DropPolicy(ast::DropPolicy {
        name,
        schema,
        table,
        if_exists,
    }))
}

/// Drive `ALTER POLICY name ON table [TO role[, ...]] [USING (expr)] [WITH CHECK (expr)]` and
/// `ALTER POLICY name ON table RENAME TO new_name`. The first form needs at least one of `TO` /
/// `USING` / `WITH CHECK`; an omitted clause leaves that part of the policy unchanged (the analyzer
/// merges).
fn parse_alter_policy(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::ALTER).map_err(syntax)?;
    parser.expect_keyword(Keyword::POLICY).map_err(syntax)?;
    let name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
    parser.expect_keyword(Keyword::ON).map_err(syntax)?;
    let (schema, table) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;

    if parser.parse_keyword(Keyword::RENAME) {
        parser.expect_keyword(Keyword::TO).map_err(syntax)?;
        let new_name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
        expect_statement_end(&mut parser)?;
        return Ok(ast::Statement::RenamePolicy(ast::RenamePolicy {
            name,
            schema,
            table,
            new_name,
        }));
    }

    let roles = if parser.parse_keyword(Keyword::TO) {
        Some(
            parser
                .parse_comma_separated(Parser::parse_identifier)
                .map_err(syntax)?
                .iter()
                .map(fold_ident)
                .collect(),
        )
    } else {
        None
    };
    let using = if parser.parse_keyword(Keyword::USING) {
        Some(parse_parenthesized_predicate(&mut parser)?)
    } else {
        None
    };
    let check = if parser.parse_keywords(&[Keyword::WITH, Keyword::CHECK]) {
        Some(parse_parenthesized_predicate(&mut parser)?)
    } else {
        None
    };
    if roles.is_none() && using.is_none() && check.is_none() {
        return unsupported("ALTER POLICY requires at least one of TO, USING, or WITH CHECK");
    }

    expect_statement_end(&mut parser)?;
    Ok(ast::Statement::AlterPolicy(ast::AlterPolicy {
        name,
        schema,
        table,
        roles,
        using,
        check,
    }))
}

/// Recognize `CREATE [TEMP|TEMPORARY] SEQUENCE ...` and drive it ourselves instead of the
/// generic parser. sqlparser's own `CREATE SEQUENCE` grammar only accepts its six options
/// (`INCREMENT`, `MINVALUE`/`MAXVALUE`, `START`, `CACHE`, `CYCLE`) in that one fixed order — real
/// SQL (and the reference engine) accepts them in any order, and `INCREMENT n` without `BY` is
/// valid wherever `INCREMENT` appears, not just first.
fn recognize_create_sequence(sql: &str) -> Option<Result<ast::Statement, Error>> {
    (starts_with_two(sql, "create", "sequence")
        || starts_with_three(sql, "create", "temp", "sequence")
        || starts_with_three(sql, "create", "temporary", "sequence"))
    .then(|| parse_create_sequence_flexible(sql))
}

/// Drive `CREATE [TEMP|TEMPORARY] SEQUENCE [IF NOT EXISTS] name [AS type] [options...]
/// [OWNED BY ...]`, accepting the six sequence options in any order and either spelling of
/// `INCREMENT`/`INCREMENT BY` and `START`/`START WITH`. Delegates the semantic checks
/// (temporary/typed/owned-by rejection, option conversion) to [`convert_create_sequence`], which
/// both this driver and the (now unreachable for `CREATE SEQUENCE`) generic path share.
fn parse_create_sequence_flexible(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::CREATE).map_err(syntax)?;
    let temporary = parser
        .parse_one_of_keywords(&[Keyword::TEMP, Keyword::TEMPORARY])
        .is_some();
    parser.expect_keyword(Keyword::SEQUENCE).map_err(syntax)?;
    let if_not_exists = parser.parse_keywords(&[Keyword::IF, Keyword::NOT, Keyword::EXISTS]);
    let name = parser.parse_object_name(false).map_err(syntax)?;

    let data_type = if parser.parse_keyword(Keyword::AS) {
        Some(parser.parse_data_type().map_err(syntax)?)
    } else {
        None
    };

    let mut options = Vec::new();
    loop {
        if parser.parse_keyword(Keyword::INCREMENT) {
            let by = parser.parse_keyword(Keyword::BY);
            options.push(sql::SequenceOptions::IncrementBy(
                parser.parse_number().map_err(syntax)?,
                by,
            ));
        } else if parser.parse_keywords(&[Keyword::NO, Keyword::MINVALUE]) {
            options.push(sql::SequenceOptions::MinValue(None));
        } else if parser.parse_keyword(Keyword::MINVALUE) {
            options.push(sql::SequenceOptions::MinValue(Some(
                parser.parse_number().map_err(syntax)?,
            )));
        } else if parser.parse_keywords(&[Keyword::NO, Keyword::MAXVALUE]) {
            options.push(sql::SequenceOptions::MaxValue(None));
        } else if parser.parse_keyword(Keyword::MAXVALUE) {
            options.push(sql::SequenceOptions::MaxValue(Some(
                parser.parse_number().map_err(syntax)?,
            )));
        } else if parser.parse_keyword(Keyword::START) {
            let with = parser.parse_keyword(Keyword::WITH);
            options.push(sql::SequenceOptions::StartWith(
                parser.parse_number().map_err(syntax)?,
                with,
            ));
        } else if parser.parse_keyword(Keyword::CACHE) {
            options.push(sql::SequenceOptions::Cache(
                parser.parse_number().map_err(syntax)?,
            ));
        } else if parser.parse_keywords(&[Keyword::NO, Keyword::CYCLE]) {
            options.push(sql::SequenceOptions::Cycle(true));
        } else if parser.parse_keyword(Keyword::CYCLE) {
            options.push(sql::SequenceOptions::Cycle(false));
        } else {
            break;
        }
    }

    let owned_by = if parser.parse_keywords(&[Keyword::OWNED, Keyword::BY]) {
        if parser.parse_keyword(Keyword::NONE) {
            Some(sql::ObjectName::from(vec![sql::Ident::new("NONE")]))
        } else {
            Some(parser.parse_object_name(false).map_err(syntax)?)
        }
    } else {
        None
    };

    expect_statement_end(&mut parser)?;
    convert_create_sequence(
        temporary,
        if_not_exists,
        &name,
        data_type.as_ref(),
        options,
        owned_by.as_ref(),
    )
    .map(ast::Statement::CreateSequence)
}

/// Recognize `ALTER SEQUENCE ...` — sqlparser has no grammar for it, so drive it here.
fn recognize_alter_sequence(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "alter", "sequence").then(|| parse_alter_sequence(sql))
}

/// Drive `ALTER SEQUENCE [IF EXISTS] name <options...>`, accepting the same options as
/// `CREATE SEQUENCE` (in any order, either spelling of `INCREMENT`/`START`) plus `RESTART [[WITH] n]`.
/// At least one option is required. Cache and the trailing `BY`/`WITH` keyword flags are cosmetic.
fn parse_alter_sequence(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;

    // A signed integer literal as an option value, converted straight to our AST expression.
    fn number(parser: &mut Parser<'_>) -> Result<ast::Expr, Error> {
        let e = parser
            .parse_number()
            .map_err(|e| Error::Syntax(e.to_string()))?;
        convert_expr(e)
    }

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::ALTER).map_err(syntax)?;
    parser.expect_keyword(Keyword::SEQUENCE).map_err(syntax)?;
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let name = parser.parse_object_name(false).map_err(syntax)?;
    let (schema, name) = table_ref_name(&name)?;

    let mut options = Vec::new();
    loop {
        if parser.parse_keyword(Keyword::INCREMENT) {
            let _by = parser.parse_keyword(Keyword::BY);
            options.push(ast::SequenceOption::Increment(number(&mut parser)?));
        } else if parser.parse_keywords(&[Keyword::NO, Keyword::MINVALUE]) {
            options.push(ast::SequenceOption::MinValue(None));
        } else if parser.parse_keyword(Keyword::MINVALUE) {
            options.push(ast::SequenceOption::MinValue(Some(number(&mut parser)?)));
        } else if parser.parse_keywords(&[Keyword::NO, Keyword::MAXVALUE]) {
            options.push(ast::SequenceOption::MaxValue(None));
        } else if parser.parse_keyword(Keyword::MAXVALUE) {
            options.push(ast::SequenceOption::MaxValue(Some(number(&mut parser)?)));
        } else if parser.parse_keyword(Keyword::START) {
            let _with = parser.parse_keyword(Keyword::WITH);
            options.push(ast::SequenceOption::Start(number(&mut parser)?));
        } else if parser.parse_keyword(Keyword::RESTART) {
            // `RESTART`, `RESTART n`, and `RESTART WITH n` are all valid — a bare `RESTART`
            // repositions to the start.
            let with = parser.parse_keyword(Keyword::WITH);
            let value =
                if with || matches!(parser.peek_token().token, Token::Number(..) | Token::Minus) {
                    Some(number(&mut parser)?)
                } else {
                    None
                };
            options.push(ast::SequenceOption::Restart(value));
        } else if parser.parse_keyword(Keyword::CACHE) {
            options.push(ast::SequenceOption::Cache(number(&mut parser)?));
        } else if parser.parse_keywords(&[Keyword::NO, Keyword::CYCLE]) {
            options.push(ast::SequenceOption::Cycle(false));
        } else if parser.parse_keyword(Keyword::CYCLE) {
            options.push(ast::SequenceOption::Cycle(true));
        } else {
            break;
        }
    }

    expect_statement_end(&mut parser)?;
    if options.is_empty() {
        return unsupported("ALTER SEQUENCE requires at least one action");
    }
    Ok(ast::Statement::AlterSequence(ast::AlterSequence {
        schema,
        name,
        if_exists,
        options,
    }))
}

/// Recognize `CREATE [OR REPLACE] TRIGGER ...`; `None` if not a `CREATE TRIGGER` statement
/// (so it falls through to the generic parser). Allocates nothing for the cheap first-words scan.
fn recognize_create_trigger(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let mut words = sql.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("create") {
        return None;
    }
    let mut w = words.next()?;
    if w.eq_ignore_ascii_case("or") {
        if !words.next()?.eq_ignore_ascii_case("replace") {
            return None;
        }
        w = words.next()?;
    }
    w.eq_ignore_ascii_case("trigger")
        .then(|| parse_create_trigger(sql))
}

/// Recognize `DROP TRIGGER [IF EXISTS] name ON table`.
fn recognize_drop_trigger(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "drop", "trigger").then(|| parse_drop_trigger(sql))
}

/// Recognize `ALTER TRIGGER name ON table RENAME TO new_name`.
fn recognize_alter_trigger(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "alter", "trigger").then(|| parse_alter_trigger(sql))
}

/// Recognize `CREATE TYPE name AS ENUM (...)`; `None` for the composite `AS (...)` form (the
/// generic parser handles that) or any other statement.
fn recognize_create_type_enum(sql: &str) -> Option<Result<ast::Statement, Error>> {
    if !starts_with_two(sql, "create", "type") {
        return None;
    }
    // Only the ENUM form — require an `AS ENUM` keyword pair so the composite form falls through.
    let lc = sql.to_ascii_lowercase();
    let tokens: Vec<&str> = lc.split_whitespace().collect();
    let is_enum = tokens
        .windows(2)
        .any(|w| matches!(w, [a, b] if *a == "as" && (*b == "enum" || b.starts_with("enum("))));
    is_enum.then(|| parse_create_type_enum(sql))
}

/// Recognize `DROP TYPE [IF EXISTS] name`.
fn recognize_drop_type(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "drop", "type").then(|| parse_drop_type(sql))
}

/// Recognize `DROP DATABASE [IF EXISTS] name [FORCE]` and the `FIX DROP DATABASE [IF EXISTS] name`
/// alias (sqlparser 0.51 has no DATABASE drop grammar, and `FIX` is not SQL, so it would reject
/// them). Bare `DROP DATABASE` backs up every table before dropping; the trailing `FORCE` keyword
/// (canonical) or leading `FIX` (alias) drops permanently without a backup.
fn recognize_drop_database(sql: &str) -> Option<Result<ast::Statement, Error>> {
    if starts_with_three(sql, "fix", "drop", "database") {
        // Strip the leading `FIX` word and parse the rest as a forced DROP DATABASE.
        let rest = sql
            .trim_start()
            .split_once(char::is_whitespace)
            .map_or("", |(_fix, rest)| rest);
        Some(parse_drop_database(rest, true))
    } else if starts_with_two(sql, "drop", "database") {
        Some(parse_drop_database(sql, false))
    } else {
        None
    }
}

/// Drive `DROP DATABASE [IF EXISTS] name [FORCE]`. `force_prefix` is set for the `FIX DROP DATABASE`
/// alias; a trailing `FORCE` keyword (`DROP DATABASE name FORCE`) is the canonical no-backup form.
fn parse_drop_database(sql: &str, force_prefix: bool) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;
    parser.expect_keyword(Keyword::DROP).map_err(syntax)?;
    parser.expect_keyword(Keyword::DATABASE).map_err(syntax)?;
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
    // `DROP DATABASE name FORCE` (canonical) or the `FIX DROP DATABASE name` alias → drop without a
    // backup; bare `DROP DATABASE name` → backup-then-drop.
    let force = force_prefix || parser.parse_keyword(Keyword::FORCE);
    Ok(ast::Statement::DropDatabase(ast::DropDatabase {
        name,
        if_exists,
        force,
    }))
}

/// Recognize `ALTER DATABASE name ...`. sqlparser 0.51's `ALTER DATABASE` grammar is narrow, so
/// accept any tail ourselves.
fn recognize_alter_database(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "alter", "database").then(|| parse_alter_database(sql))
}

/// Drive `ALTER DATABASE name ...`: the name, and what the rest asks for. `RENAME TO name` and
/// `OWNER TO role` are read as such when the statement ends there; any other tail is accepted as
/// [`ast::AlterDatabaseAction::Other`] (no database-level options exist to apply).
fn parse_alter_database(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;
    parser.expect_keyword(Keyword::ALTER).map_err(syntax)?;
    parser.expect_keyword(Keyword::DATABASE).map_err(syntax)?;
    let name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
    let action = alter_database_action(&mut parser).unwrap_or(ast::AlterDatabaseAction::Other);
    Ok(ast::Statement::AlterDatabase(ast::AlterDatabase {
        name,
        action,
    }))
}

/// The `RENAME TO name` or `OWNER TO role` an `ALTER DATABASE` names, when that is the whole rest
/// of the statement; `None` for anything else.
fn alter_database_action(parser: &mut Parser<'_>) -> Option<ast::AlterDatabaseAction> {
    use sqlparser::keywords::Keyword;
    use sqlparser::tokenizer::Word;

    let action = if parser.parse_keywords(&[Keyword::RENAME, Keyword::TO]) {
        ast::AlterDatabaseAction::Rename(fold_ident(&parser.parse_identifier().ok()?))
    } else if parser.parse_keywords(&[Keyword::OWNER, Keyword::TO]) {
        let role = match parser.peek_token().token {
            Token::Word(Word {
                keyword: Keyword::CURRENT_USER | Keyword::CURRENT_ROLE,
                quote_style: None,
                ..
            }) => {
                parser.next_token();
                ast::RoleSpec::CurrentUser
            },
            Token::Word(Word {
                keyword: Keyword::SESSION_USER,
                quote_style: None,
                ..
            }) => {
                parser.next_token();
                ast::RoleSpec::SessionUser
            },
            _ => ast::RoleSpec::Named(fold_ident(&parser.parse_identifier().ok()?)),
        };
        ast::AlterDatabaseAction::Owner(role)
    } else {
        return None;
    };
    expect_statement_end(parser).ok()?;
    Some(action)
}

/// Drive `CREATE TYPE name AS ENUM ('a', 'b', ...)`. The labels are single-quoted string
/// literals in declaration order; a trailing comma before `)` is allowed.
fn parse_create_type_enum(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;
    parser.expect_keyword(Keyword::CREATE).map_err(syntax)?;
    parser.expect_keyword(Keyword::TYPE).map_err(syntax)?;
    let name = type_create_name(&parser.parse_object_name(false).map_err(syntax)?, "type")?;
    parser.expect_keyword(Keyword::AS).map_err(syntax)?;
    parser.expect_keyword(Keyword::ENUM).map_err(syntax)?;
    parser.expect_token(&Token::LParen).map_err(syntax)?;
    let mut labels = Vec::new();
    loop {
        labels.push(parser.parse_literal_string().map_err(syntax)?);
        if parser.consume_token(&Token::Comma) {
            if parser.peek_token().token == Token::RParen {
                break; // trailing comma
            }
            continue;
        }
        break;
    }
    parser.expect_token(&Token::RParen).map_err(syntax)?;
    Ok(ast::Statement::CreateEnum(ast::CreateEnum { name, labels }))
}

/// Convert sqlparser's generic `CREATE TYPE name AS (field type, ...)` into a [`ast::CreateComposite`].
///
/// Only the composite representation is in surface; the `RANGE` / base-SQL-definition forms are
/// rejected loudly. Each attribute's declared type is validated to be a supported built-in (so an
/// unknown field type is a loud error here, not a broken type) and stored as canonical SQL text for
/// the type registry; a `COLLATE` on a field is rejected rather than silently dropped.
fn convert_create_composite(
    name: &sql::ObjectName,
    representation: Option<sql::UserDefinedTypeRepresentation>,
) -> Result<ast::Statement, Error> {
    let Some(sql::UserDefinedTypeRepresentation::Composite { attributes }) = representation else {
        return unsupported(
            "only CREATE TYPE name AS (field type, ...) and CREATE TYPE name AS ENUM (...) are supported",
        );
    };
    if attributes.is_empty() {
        return unsupported("CREATE TYPE ... AS (...) requires at least one field");
    }
    let mut fields = Vec::with_capacity(attributes.len());
    for attr in attributes {
        if attr.collation.is_some() {
            return unsupported("CREATE TYPE field with COLLATE is not supported");
        }
        // Validate the field type is a supported built-in, then keep its canonical SQL text so the
        // registry can re-parse it via `parse_column_type`. A plain name that is no built-in may be
        // another composite type; it is kept folded, and the executor checks that it exists.
        let type_sql = match ddl::convert_data_type(&attr.data_type) {
            Ok(_) => attr.data_type.to_string(),
            Err(Error::ObjectNotFound(msg)) => match &attr.data_type {
                sql::DataType::Custom(n, args) if args.is_empty() && n.0.len() <= 2 => {
                    type_ref_name(n, "a type")?
                },
                _ => return Err(Error::ObjectNotFound(msg)),
            },
            Err(e) => return Err(e),
        };
        fields.push((fold_ident(&attr.name), type_sql));
    }
    Ok(ast::Statement::CreateComposite(ast::CreateComposite {
        name: type_create_name(name, "type")?,
        fields,
    }))
}

/// Drive `DROP TYPE [IF EXISTS] name`.
fn parse_drop_type(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;
    parser.expect_keyword(Keyword::DROP).map_err(syntax)?;
    parser.expect_keyword(Keyword::TYPE).map_err(syntax)?;
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let name = type_ref_name(&parser.parse_object_name(false).map_err(syntax)?, "a type")?;
    Ok(ast::Statement::DropType(ast::DropType {
        name,
        if_exists,
        missing: false,
    }))
}

/// Recognize `CREATE DOMAIN name [AS] base_type [constraints]`.
fn recognize_create_domain(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "create", "domain").then(|| parse_create_domain(sql))
}

/// Recognize `DROP DOMAIN [IF EXISTS] name`.
fn recognize_drop_domain(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "drop", "domain").then(|| parse_drop_domain(sql))
}

/// Drive `CREATE DOMAIN name [AS] base_type [ [CONSTRAINT c] { NOT NULL | NULL | CHECK (expr) } ]*`.
/// The base type must be a built-in type; a `CHECK` predicate uses the `VALUE` placeholder for the
/// column value (substituted when a column of the domain is created). `DEFAULT` / `COLLATE` are not
/// modelled yet and are rejected rather than silently ignored.
fn parse_create_domain(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;
    parser.expect_keyword(Keyword::CREATE).map_err(syntax)?;
    parser.expect_keyword(Keyword::DOMAIN).map_err(syntax)?;
    let name = type_create_name(&parser.parse_object_name(false).map_err(syntax)?, "domain")?;
    let _ = parser.parse_keyword(Keyword::AS); // `AS` is optional
    let base = parser.parse_data_type().map_err(syntax)?;
    // The base must be a built-in type — resolve it now so an unknown/unsupported one is a loud
    // parse error rather than a broken domain.
    ddl::convert_data_type(&base)?;
    let base_type_sql = base.to_string();

    let mut not_null = false;
    let mut checks = Vec::new();
    loop {
        if parser.parse_keyword(Keyword::CONSTRAINT) {
            let _ = parser.parse_identifier().map_err(syntax)?; // a name we do not persist
        }
        if parser.parse_keywords(&[Keyword::NOT, Keyword::NULL]) {
            not_null = true;
        } else if parser.parse_keyword(Keyword::NULL) {
            not_null = false;
        } else if parser.parse_keyword(Keyword::CHECK) {
            parser.expect_token(&Token::LParen).map_err(syntax)?;
            let expr = parser.parse_expr().map_err(syntax)?;
            parser.expect_token(&Token::RParen).map_err(syntax)?;
            checks.push(expr.to_string());
        } else if parser.parse_keyword(Keyword::DEFAULT) {
            return unsupported("CREATE DOMAIN with a DEFAULT is not supported yet");
        } else if parser.parse_keyword(Keyword::COLLATE) {
            return unsupported("CREATE DOMAIN with COLLATE is not supported");
        } else {
            break;
        }
    }
    // No trailing content (keeps the surface single-statement).
    match parser.next_token().token {
        Token::EOF | Token::SemiColon => {},
        other => {
            return Err(Error::Syntax(format!(
                "unexpected trailing token in CREATE DOMAIN: {other}"
            )));
        },
    }
    Ok(ast::Statement::CreateDomain(ast::CreateDomain {
        name,
        base_type_sql,
        not_null,
        checks,
    }))
}

/// Drive `DROP DOMAIN [IF EXISTS] name`.
fn parse_drop_domain(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;
    parser.expect_keyword(Keyword::DROP).map_err(syntax)?;
    parser.expect_keyword(Keyword::DOMAIN).map_err(syntax)?;
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let name = type_ref_name(
        &parser.parse_object_name(false).map_err(syntax)?,
        "a domain",
    )?;
    Ok(ast::Statement::DropDomain(ast::DropDomain {
        name,
        if_exists,
        missing: false,
    }))
}

/// Parse a single column type from its canonical SQL text (e.g. a domain's stored base type) into a
/// [`ColumnType`]. The text must be exactly one built-in type.
pub fn parse_column_type(text: &str) -> Result<nusadb_core::ColumnType, Error> {
    use sqlparser::parser::ParserError;
    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(text)
        .map_err(syntax)?;
    let dt = parser.parse_data_type().map_err(syntax)?;
    ddl::convert_data_type(&dt)
}

/// The synthetic element or precision check of a column of the type `type_sql`, as
/// `(name, predicate)`.
///
/// Only an array narrower than the one an array keeps (`SMALLINT[]`, `INTEGER[]`,
/// `NUMERIC(p, s)[]`) and a temporal type with fewer than six fractional digits (`TIMESTAMP(0)`)
/// have one; any other type gives `None`. A domain over such a type holds its columns to that
/// element or precision, as a column declared of the base type is held.
pub fn array_element_type_check(
    column: &str,
    type_sql: &str,
) -> Result<Option<(String, String)>, Error> {
    use sqlparser::parser::ParserError;
    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(type_sql)
        .map_err(syntax)?;
    let dt = parser.parse_data_type().map_err(syntax)?;
    let check = match ddl::array_element_check(column, &dt)? {
        Some(check) => Some(check),
        None => ddl::time_precision_check(column, &dt)?,
    };
    Ok(match check {
        Some(ast::TableConstraint::Check {
            name: Some(name),
            predicate_sql,
            ..
        }) => Some((name, predicate_sql)),
        _ => None,
    })
}

/// Rewrite a domain `CHECK` predicate for a specific column.
///
/// Every unquoted `VALUE` identifier is replaced with `column`, double-quoted. Only `Word` tokens
/// are substituted, so a `VALUE` inside a string literal or a quoted identifier is left untouched
/// (the tokenizer keeps those as distinct token kinds), and the surrounding text — including
/// spacing — is preserved verbatim so the result re-parses identically.
pub fn substitute_check_value(predicate_sql: &str, column: &str) -> Result<String, Error> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let dialect = NusaParserDialect;
    let tokens = Tokenizer::new(&dialect, predicate_sql)
        .tokenize()
        .map_err(|e| Error::Syntax(e.to_string()))?;
    let quoted_col = format!("\"{}\"", column.replace('"', "\"\""));
    let mut out = String::with_capacity(predicate_sql.len() + column.len());
    for tok in tokens {
        match &tok {
            Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("value") => {
                out.push_str(&quoted_col);
            },
            other => out.push_str(&other.to_string()),
        }
    }
    Ok(out)
}

/// The positions in `tokens` that name the column `column` in an expression stored as SQL text: a
/// bare or quoted identifier (alone, or as the last part of a qualified name) that is not a
/// function name, a cast's target type, a qualifier of something else, or a field read out of a
/// composite value. A bare word matches the column's folded name, a quoted one matches it exactly.
/// String literals are separate tokens, so text inside them never counts.
fn column_ref_positions(tokens: &[Token], column: &str) -> Vec<usize> {
    let significant = |at: usize| !matches!(tokens.get(at), Some(Token::Whitespace(_)));
    let next = |at: usize| (at + 1..tokens.len()).find(|&i| significant(i));
    let prev = |at: usize| (0..at).rev().find(|&i| significant(i));
    let mut out = Vec::new();
    for (at, token) in tokens.iter().enumerate() {
        let Token::Word(word) = token else {
            continue;
        };
        let named = if word.quote_style.is_some() {
            word.value == column
        } else {
            word.value.to_lowercase() == column
        };
        if !named {
            continue;
        }
        let after = next(at).and_then(|i| tokens.get(i));
        if matches!(after, Some(Token::LParen | Token::Period)) {
            continue;
        }
        let before = prev(at);
        match before.and_then(|i| tokens.get(i)) {
            Some(Token::DoubleColon) => continue,
            Some(Token::Period)
                if matches!(
                    before.and_then(prev).and_then(|i| tokens.get(i)),
                    Some(Token::RParen)
                ) =>
            {
                continue;
            },
            _ => {},
        }
        out.push(at);
    }
    out
}

/// Whether the expression text `sql` refers to the column `column` (see [`column_ref_positions`]).
/// Text that does not tokenize counts as a reference when it contains the name at all, erring
/// toward a dependency rather than away from one.
pub(crate) fn sql_references_column(sql: &str, column: &str) -> bool {
    Tokenizer::new(&NusaParserDialect, sql)
        .tokenize()
        .map_or_else(
            |_| sql.to_lowercase().contains(&column.to_lowercase()),
            |tokens| !column_ref_positions(&tokens, column).is_empty(),
        )
}

/// Whether the query text `sql` reads every column of the tables it names without naming them: a
/// `*` or `t.*` in a select list, or a `NATURAL` join, whose columns depend on what each table has
/// right now. A `count(*)` does not count. Text that does not tokenize counts, erring toward a
/// dependency.
pub(crate) fn sql_reads_all_columns(sql: &str) -> bool {
    use sqlparser::keywords::Keyword;
    let Ok(tokens) = Tokenizer::new(&NusaParserDialect, sql).tokenize() else {
        return true;
    };
    let significant: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    significant
        .iter()
        .enumerate()
        .any(|(at, token)| match token {
            Token::Word(w) => w.quote_style.is_none() && w.keyword == Keyword::NATURAL,
            Token::Mul => match at.checked_sub(1).and_then(|i| significant.get(i)) {
                Some(Token::Comma | Token::Period) => true,
                Some(Token::Word(w)) => {
                    w.quote_style.is_none()
                        && matches!(
                            w.keyword,
                            Keyword::SELECT | Keyword::DISTINCT | Keyword::ALL
                        )
                },
                _ => false,
            },
            _ => false,
        })
}

/// Rewrite each reference to the column `from` in the expression text `sql` to the quoted name
/// `to`, leaving every other character as it was, so the result re-parses to the same expression
/// over the renamed column.
///
/// # Errors
/// [`Error::Syntax`] when the text does not tokenize.
pub(crate) fn rename_column_in_sql(sql: &str, from: &str, to: &str) -> Result<String, Error> {
    let tokens = Tokenizer::new(&NusaParserDialect, sql)
        .tokenize()
        .map_err(|e| Error::Syntax(e.to_string()))?;
    let positions = column_ref_positions(&tokens, from);
    if positions.is_empty() {
        return Ok(sql.to_owned());
    }
    let quoted = format!("\"{}\"", to.replace('"', "\"\""));
    let mut out = String::with_capacity(sql.len() + to.len());
    for (at, token) in tokens.iter().enumerate() {
        if positions.contains(&at) {
            out.push_str(&quoted);
        } else {
            out.push_str(&token.to_string());
        }
    }
    Ok(out)
}

/// The default expression text `sql` with the sequence name of each `nextval`, `currval` and
/// `setval` call replaced by what `bind` returns for it. Only a name written as a string literal
/// right after the call's opening parenthesis is replaced (`nextval('s')`, `nextval('s'::regclass)`),
/// or right inside a `CAST` there (`nextval(CAST('s' AS regclass))`); the rest of the text is kept
/// as written, comments and spacing included.
///
/// # Errors
/// `42601` for text that does not tokenize; whatever `bind` returns.
pub(crate) fn rewrite_sequence_names(
    sql: &str,
    bind: &mut dyn FnMut(&str) -> Result<String, Error>,
) -> Result<String, Error> {
    let mut edits = Vec::new();
    for (span, text, whole) in sequence_name_literals(sql)? {
        if whole {
            edits.push((span, bind(&text)?));
        }
    }
    if edits.is_empty() {
        return Ok(sql.to_owned());
    }
    let mut out = String::with_capacity(sql.len() + edits.len() * 16);
    let mut copied = 0;
    for (span, text) in edits {
        let (Some(start), Some(end)) = (byte_offset(sql, span.start), byte_offset(sql, span.end))
        else {
            return Err(Error::Internal(
                "a sequence name in a column default lies outside its text".to_owned(),
            ));
        };
        if start < copied
            || !sql
                .get(start..end)
                .is_some_and(|literal| literal.starts_with('\''))
        {
            return Err(Error::Internal(
                "a sequence name in a column default is not where it was read".to_owned(),
            ));
        }
        out.push_str(sql.get(copied..start).unwrap_or_default());
        out.push('\'');
        out.push_str(&text.replace('\'', "''"));
        out.push('\'');
        copied = end;
    }
    out.push_str(sql.get(copied..).unwrap_or_default());
    Ok(out)
}

/// Whether a `nextval`, `currval` or `setval` call of `sql` names its sequence with a string literal
/// that is only part of the name (`nextval('app.' || 'ids')`): [`rewrite_sequence_names`] binds no
/// such literal, as it is not a sequence name.
///
/// # Errors
/// `42601` for text that does not tokenize.
pub(crate) fn names_sequence_in_part(sql: &str) -> Result<bool, Error> {
    Ok(sequence_name_literals(sql)?
        .iter()
        .any(|(_, _, whole)| !*whole))
}

/// The string literal right after the opening parenthesis of each `nextval`, `currval` and `setval`
/// call of `sql`, or right inside a `CAST` there, with where it lies and whether it is the whole
/// sequence name: followed by the call's end or next argument, or by `::` or `AS` casting it.
///
/// # Errors
/// `42601` for text that does not tokenize.
fn sequence_name_literals(
    sql: &str,
) -> Result<Vec<(sqlparser::tokenizer::Span, String, bool)>, Error> {
    let tokens = Tokenizer::new(&NusaParserDialect, sql)
        .tokenize_with_location()
        .map_err(|e| Error::Syntax(e.to_string()))?;
    let significant: Vec<&TokenWithSpan> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .collect();
    let mut found = Vec::new();
    for (at, call) in significant.iter().enumerate() {
        let Token::Word(word) = &call.token else {
            continue;
        };
        let names_function = word.quote_style.is_none()
            && ["nextval", "currval", "setval"]
                .iter()
                .any(|f| word.value.eq_ignore_ascii_case(f));
        // `x.nextval(...)` is a function of that name somewhere else.
        let qualified = at
            .checked_sub(1)
            .and_then(|before| significant.get(before))
            .is_some_and(|before| matches!(before.token, Token::Period));
        if !names_function || qualified {
            continue;
        }
        let is_word = |t: Option<&&TokenWithSpan>, w: &str| {
            t.is_some_and(|t| {
                matches!(&t.token, Token::Word(word) if word.quote_style.is_none()
                    && word.value.eq_ignore_ascii_case(w))
            })
        };
        let is_open = |t: Option<&&TokenWithSpan>| t.is_some_and(|t| t.token == Token::LParen);
        if !is_open(significant.get(at + 1)) {
            continue;
        }
        let name_at =
            if is_word(significant.get(at + 2), "cast") && is_open(significant.get(at + 3)) {
                at + 4
            } else {
                at + 2
            };
        if let Some(name) = significant.get(name_at)
            && let Token::SingleQuotedString(text) = &name.token
        {
            let after = significant.get(name_at + 1);
            let whole = after.is_some_and(|t| {
                matches!(t.token, Token::RParen | Token::Comma | Token::DoubleColon)
            }) || is_word(after, "as");
            found.push((name.span, text.clone(), whole));
        }
    }
    Ok(found)
}

/// The byte offset in `sql` of the tokenizer location `at` (lines and columns counted in
/// characters from 1), or `None` when `sql` has no such place.
fn byte_offset(sql: &str, at: sqlparser::tokenizer::Location) -> Option<usize> {
    let (mut line, mut column) = (1_u64, 1_u64);
    for (offset, c) in sql.char_indices() {
        if (line, column) == (at.line, at.column) {
            return Some(offset);
        }
        if c == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    ((line, column) == (at.line, at.column)).then_some(sql.len())
}

/// Rewrite `sql`, an expression stored as text (a column default, a generation expression or a
/// trigger's `WHEN`), with the type names it casts to by name alone written with their schema:
/// `'a'::mood` becomes `'a'::app.mood` when `bind("mood")` answers `app`. A type name is a word
/// after `::` or after `AS` (such an expression holds no query, so its only `AS` is a `CAST`'s),
/// as the parser folds it. A name already qualified, one `bind` answers `None` for, and anything in
/// a literal or a quoted name's text are left as written.
///
/// # Errors
/// `sql` does not tokenize.
pub(crate) fn rewrite_type_names(
    sql: &str,
    bind: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<String, Error> {
    let tokens = Tokenizer::new(&NusaParserDialect, sql)
        .tokenize_with_location()
        .map_err(|e| Error::Syntax(e.to_string()))?;
    let significant: Vec<&TokenWithSpan> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .collect();
    let mut edits = Vec::new();
    for (at, name) in significant.iter().enumerate().skip(1) {
        let Token::Word(word) = &name.token else {
            continue;
        };
        let after_cast = significant
            .get(at - 1)
            .is_some_and(|before| match &before.token {
                Token::DoubleColon => true,
                Token::Word(w) => w.quote_style.is_none() && w.keyword == Keyword::AS,
                _ => false,
            });
        let qualified = significant
            .get(at + 1)
            .is_some_and(|after| after.token == Token::Period);
        if !after_cast || qualified {
            continue;
        }
        let folded = if word.quote_style.is_some() {
            word.value.clone()
        } else {
            word.value.to_lowercase()
        };
        // A quoted name with a dot is the default schema's (made by an earlier release).
        if folded.contains('.') {
            continue;
        }
        if let Some(schema) = bind(&folded) {
            edits.push((name.span, schema));
        }
    }
    if edits.is_empty() {
        return Ok(sql.to_owned());
    }
    let mut out = String::with_capacity(sql.len() + edits.len() * 16);
    let mut copied = 0;
    for (span, schema) in edits {
        let Some(start) = byte_offset(sql, span.start).filter(|start| *start >= copied) else {
            return Err(Error::Internal(
                "a type name in a stored expression is not where it was read".to_owned(),
            ));
        };
        out.push_str(sql.get(copied..start).unwrap_or_default());
        out.push_str(&schema_qualifier(&schema));
        out.push('.');
        copied = start;
    }
    out.push_str(sql.get(copied..).unwrap_or_default());
    Ok(out)
}

/// `schema` as it is written before a name: as it is when it reads back as itself unquoted, else
/// quoted.
fn schema_qualifier(schema: &str) -> String {
    let plain = schema
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && schema
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && sqlparser::keywords::ALL_KEYWORDS
            .binary_search(&schema.to_ascii_uppercase().as_str())
            .is_err();
    if plain {
        schema.to_owned()
    } else {
        format!("\"{}\"", schema.replace('"', "\"\""))
    }
}

#[cfg(test)]
mod type_name_tests {
    use super::rewrite_type_names;

    fn qualify(sql: &str) -> String {
        rewrite_type_names(sql, &mut |name| match name {
            "mood" | "Pair" => Some("app".to_owned()),
            "lvl" => Some("Odd Schema".to_owned()),
            "tone" => Some("select".to_owned()),
            _ => None,
        })
        .unwrap()
    }

    #[test]
    fn only_a_type_named_by_name_alone_in_a_cast_is_qualified() {
        assert_eq!(qualify("'a'::mood"), "'a'::app.mood");
        assert_eq!(qualify("'a' :: MOOD"), "'a' :: app.MOOD");
        assert_eq!(qualify("CAST('a' AS mood)"), "CAST('a' AS app.mood)");
        assert_eq!(qualify("ROW(1, 2)::\"Pair\""), "ROW(1, 2)::app.\"Pair\"");
        assert_eq!(qualify("'a'::mood[]"), "'a'::app.mood[]");
        assert_eq!(qualify("'a'::lvl"), "'a'::\"Odd Schema\".lvl");
        assert_eq!(qualify("'a'::tone"), "'a'::\"select\".tone");
        // Already qualified, not a type position, inside a literal, unknown or built in.
        assert_eq!(qualify("'a'::other.mood"), "'a'::other.mood");
        assert_eq!(qualify("mood > 1"), "mood > 1");
        assert_eq!(qualify("'::mood'"), "'::mood'");
        assert_eq!(qualify("'a'::text"), "'a'::text");
        assert_eq!(qualify("'a'::\"app.mood\""), "'a'::\"app.mood\"");
        assert_eq!(
            qualify("('high'::lvl < 'low'::lvl) AND CAST(x AS INT) > 0"),
            "('high'::\"Odd Schema\".lvl < 'low'::\"Odd Schema\".lvl) AND CAST(x AS INT) > 0"
        );
    }
}

#[cfg(test)]
mod sequence_name_tests {
    use super::rewrite_sequence_names;

    fn qualify(sql: &str) -> String {
        rewrite_sequence_names(sql, &mut |name| Ok(format!("app.{name}"))).unwrap()
    }

    #[test]
    fn only_the_literal_name_of_a_sequence_call_is_rewritten() {
        assert_eq!(qualify("nextval('s')"), "nextval('app.s')");
        assert_eq!(
            qualify("NEXTVAL ( 's'::REGCLASS )"),
            "NEXTVAL ( 'app.s'::REGCLASS )"
        );
        assert_eq!(
            qualify("'nextval(''s'')' || nextval('s') || currval('t')"),
            "'nextval(''s'')' || nextval('app.s') || currval('app.t')"
        );
        assert_eq!(
            qualify("nextval(CAST('s' AS REGCLASS))"),
            "nextval(CAST('app.s' AS REGCLASS))"
        );
        assert_eq!(qualify("x.nextval('s')"), "x.nextval('s')");
        assert_eq!(qualify("\"nextval\"('s')"), "\"nextval\"('s')");
        assert_eq!(qualify("nextval(lower('S'))"), "nextval(lower('S'))");
        assert_eq!(
            qualify("length('é') +\n nextval('s')"),
            "length('é') +\n nextval('app.s')"
        );
        assert_eq!(qualify("nextval('it''s')"), "nextval('app.it''s')");
        assert_eq!(qualify("1 + 2"), "1 + 2");
        assert_eq!(qualify("nextval('a' || 'pp.s')"), "nextval('a' || 'pp.s')");
    }

    #[test]
    fn a_literal_joined_to_more_text_names_a_sequence_in_part() {
        use super::names_sequence_in_part;
        assert!(names_sequence_in_part("nextval('a' || 'pp.s') > 0").unwrap());
        assert!(names_sequence_in_part("currval('s' || '') > 0").unwrap());
        assert!(!names_sequence_in_part("nextval('app.s') > 0").unwrap());
        assert!(!names_sequence_in_part("nextval('s'::regclass) > 0").unwrap());
        assert!(!names_sequence_in_part("nextval(concat('a', 'b')) > 0").unwrap());
        assert!(!names_sequence_in_part("'x' || 'y' = new.s").unwrap());
    }
}

#[cfg(test)]
mod column_reference_tests {
    use super::{rename_column_in_sql, sql_references_column};

    #[test]
    fn a_reference_is_an_identifier_not_a_literal_or_a_function() {
        assert!(sql_references_column("b > 0", "b"));
        assert!(sql_references_column("B > 0", "b"));
        assert!(sql_references_column("\"b\" > 0", "b"));
        assert!(sql_references_column("t.b > 0", "b"));
        assert!(!sql_references_column("\"B\" > 0", "b"));
        assert!(!sql_references_column("a <> 'b'", "b"));
        assert!(!sql_references_column("bb > 0", "b"));
        assert!(!sql_references_column("length(a) > 0", "length"));
        assert!(!sql_references_column("a::text <> ''", "text"));
        assert!(!sql_references_column("(a).b > 0", "b"));
        assert!(!sql_references_column("b.a > 0", "b"));
    }

    #[test]
    fn a_star_or_a_natural_join_reads_every_column() {
        use super::sql_reads_all_columns as all;
        assert!(all("SELECT * FROM t"));
        assert!(all("SELECT DISTINCT * FROM t"));
        assert!(all("SELECT a, * FROM t"));
        assert!(all("SELECT t.* FROM t"));
        assert!(all("SELECT id FROM t NATURAL JOIN w"));
        assert!(!all("SELECT count(*) FROM t"));
        assert!(!all("SELECT a * b FROM t"));
        assert!(!all("SELECT 2 * a FROM t"));
    }

    #[test]
    fn a_rename_rewrites_only_the_references() {
        assert_eq!(
            rename_column_in_sql("b > 0 AND a <> 'b'", "b", "c").unwrap(),
            "\"c\" > 0 AND a <> 'b'"
        );
        assert_eq!(
            rename_column_in_sql("lower(B) = t.b", "b", "New").unwrap(),
            "lower(\"New\") = t.\"New\""
        );
        assert_eq!(rename_column_in_sql("bb > 0", "b", "c").unwrap(), "bb > 0");
    }
}

#[cfg(test)]
mod domain_rewrite_tests {
    use super::substitute_check_value;

    #[test]
    fn value_identifier_is_replaced_but_not_inside_a_string() {
        assert_eq!(
            substitute_check_value("VALUE > 0 AND value < 150", "age").unwrap(),
            "\"age\" > 0 AND \"age\" < 150"
        );
        // `VALUE` inside a string literal or as part of another identifier is left alone.
        assert_eq!(
            substitute_check_value("VALUE <> 'no VALUE here'", "v").unwrap(),
            "\"v\" <> 'no VALUE here'"
        );
        assert_eq!(
            substitute_check_value("my_value > 0", "c").unwrap(),
            "my_value > 0"
        );
    }
}

/// Drive `CREATE [OR REPLACE] TRIGGER name {BEFORE|AFTER} {INSERT|UPDATE|DELETE}[ OR ...] ON table
/// [FOR EACH {ROW|STATEMENT}] [WHEN (cond)] <action>`. The `WHEN` predicate and the action are
/// captured as canonical SQL text (so they can be re-parsed, `NEW`/`OLD`-substituted, and run when
/// the trigger fires). The action is either a single data statement (INSERT/UPDATE/DELETE/SELECT) or
/// `EXECUTE {FUNCTION|PROCEDURE} name()`, which runs a NusaScript function's body with `NEW`/`OLD`
/// bound.
fn parse_create_trigger(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::CREATE).map_err(syntax)?;
    let or_replace = parser.parse_keywords(&[Keyword::OR, Keyword::REPLACE]);
    parser.expect_keyword(Keyword::TRIGGER).map_err(syntax)?;
    let name = fold_ident(&parser.parse_identifier().map_err(syntax)?);

    let timing = if parser.parse_keyword(Keyword::BEFORE) {
        ast::TriggerTiming::Before
    } else if parser.parse_keyword(Keyword::AFTER) {
        ast::TriggerTiming::After
    } else if parser.parse_keywords(&[Keyword::INSTEAD, Keyword::OF]) {
        ast::TriggerTiming::InsteadOf
    } else {
        return unsupported("trigger timing must be BEFORE or AFTER");
    };

    let mut events = Vec::new();
    loop {
        let event = match parser.parse_one_of_keywords(&[
            Keyword::INSERT,
            Keyword::UPDATE,
            Keyword::DELETE,
        ]) {
            Some(Keyword::INSERT) => ast::TriggerEvent::Insert,
            Some(Keyword::UPDATE) => ast::TriggerEvent::Update,
            Some(Keyword::DELETE) => ast::TriggerEvent::Delete,
            _ => return unsupported("trigger event must be INSERT, UPDATE, or DELETE"),
        };
        if !events.contains(&event) {
            events.push(event);
        }
        if !parser.parse_keyword(Keyword::OR) {
            break;
        }
    }

    parser.expect_keyword(Keyword::ON).map_err(syntax)?;
    let (schema, table) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;

    // `FOR EACH ROW | STATEMENT` is optional; it defaults to ROW (the form that binds NEW/OLD).
    let for_each = if parser.parse_keyword(Keyword::FOR) {
        parser.expect_keyword(Keyword::EACH).map_err(syntax)?;
        if parser.parse_keyword(Keyword::ROW) {
            ast::TriggerForEach::Row
        } else if parser.parse_keyword(Keyword::STATEMENT) {
            ast::TriggerForEach::Statement
        } else {
            return unsupported("FOR EACH expects ROW or STATEMENT");
        }
    } else {
        ast::TriggerForEach::Row
    };

    let when = if parser.parse_keyword(Keyword::WHEN) {
        Some(parse_parenthesized_predicate(&mut parser)?)
    } else {
        None
    };

    let action = parse_trigger_action(&mut parser)?;

    expect_statement_end(&mut parser)?;
    Ok(ast::Statement::CreateTrigger(ast::CreateTrigger {
        name,
        or_replace,
        timing,
        events,
        schema,
        table,
        for_each,
        when,
        action,
    }))
}

/// Parse a trigger's action into canonical text: either `EXECUTE {FUNCTION|PROCEDURE} name()`
/// (canonicalized to `EXECUTE FUNCTION name()`, which runs a NusaScript function's body with
/// `NEW`/`OLD` bound) or a single trailing data statement (INSERT/UPDATE/DELETE/SELECT). The text is
/// re-parsed and `NEW`/`OLD`-substituted when the trigger fires.
fn parse_trigger_action(parser: &mut Parser<'_>) -> Result<String, Error> {
    use sqlparser::keywords::Keyword;

    let syntax = |e: sqlparser::parser::ParserError| Error::Syntax(e.to_string());
    if parser.parse_keyword(Keyword::EXECUTE) {
        // `EXECUTE FUNCTION`/`EXECUTE PROCEDURE` are equivalent here (as in the reference surface).
        if parser
            .parse_one_of_keywords(&[Keyword::FUNCTION, Keyword::PROCEDURE])
            .is_none()
        {
            return unsupported("EXECUTE in a trigger action must name a FUNCTION or PROCEDURE");
        }
        let func = match table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)? {
            (Some(schema), name) => format!("{schema}.{name}"),
            (None, name) => name,
        };
        parser
            .expect_token(&sqlparser::tokenizer::Token::LParen)
            .map_err(syntax)?;
        // Trigger-function arguments populate `TG_ARGV`, which NusaScript does not expose — reject
        // them rather than silently drop the arguments.
        if !parser.consume_token(&sqlparser::tokenizer::Token::RParen) {
            return unsupported(
                "trigger function arguments (TG_ARGV) are not supported; use EXECUTE FUNCTION name()",
            );
        }
        return Ok(format!("EXECUTE FUNCTION {func}()"));
    }
    let action_stmt = parser.parse_statement().map_err(syntax)?;
    let action = action_stmt.to_string();
    let converted = convert_statement(action_stmt)?;
    if !matches!(
        converted,
        ast::Statement::Insert(_)
            | ast::Statement::Update(_)
            | ast::Statement::Delete(_)
            | ast::Statement::Select(_)
            | ast::Statement::SetOperation(_)
    ) {
        return unsupported(
            "a trigger action must be an INSERT, UPDATE, DELETE, or SELECT statement, or \
             EXECUTE FUNCTION name()",
        );
    }
    Ok(action)
}

/// Drive `DROP TRIGGER [IF EXISTS] name ON table`.
fn parse_drop_trigger(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::DROP).map_err(syntax)?;
    parser.expect_keyword(Keyword::TRIGGER).map_err(syntax)?;
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
    parser.expect_keyword(Keyword::ON).map_err(syntax)?;
    let (schema, table) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
    expect_statement_end(&mut parser)?;
    Ok(ast::Statement::DropTrigger(ast::DropTrigger {
        name,
        schema,
        table,
        if_exists,
    }))
}

/// Drive `ALTER TRIGGER name ON table RENAME TO new_name` — the only `ALTER TRIGGER` form
/// (enable/disable ride `ALTER TABLE ... {ENABLE|DISABLE} TRIGGER`, matching the reference
/// surface).
fn parse_alter_trigger(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::ALTER).map_err(syntax)?;
    parser.expect_keyword(Keyword::TRIGGER).map_err(syntax)?;
    let name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
    parser.expect_keyword(Keyword::ON).map_err(syntax)?;
    let (schema, table) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
    if !parser.parse_keywords(&[Keyword::RENAME, Keyword::TO]) {
        return unsupported(
            "ALTER TRIGGER supports only RENAME TO; use ALTER TABLE ... {ENABLE|DISABLE} TRIGGER \
             to enable or disable a trigger",
        );
    }
    let new_name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
    expect_statement_end(&mut parser)?;
    Ok(ast::Statement::AlterTrigger(ast::AlterTrigger {
        name,
        schema,
        table,
        new_name,
    }))
}

/// Recognize `CREATE [OR REPLACE] PROCEDURE ...`; `None` if not a `CREATE PROCEDURE`.
fn recognize_create_procedure(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let mut words = sql.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("create") {
        return None;
    }
    let mut w = words.next()?;
    if w.eq_ignore_ascii_case("or") {
        if !words.next()?.eq_ignore_ascii_case("replace") {
            return None;
        }
        w = words.next()?;
    }
    w.eq_ignore_ascii_case("procedure")
        .then(|| parse_create_procedure(sql))
}

/// Recognize `DROP PROCEDURE [IF EXISTS] name`.
fn recognize_drop_procedure(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "drop", "procedure").then(|| parse_drop_procedure(sql))
}

/// Recognize `CALL name(args)`.
fn recognize_call(sql: &str) -> Option<Result<ast::Statement, Error>> {
    sql.split_whitespace()
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("call"))
        .then(|| parse_call(sql))
}

/// Parse a body of one or more `;`-separated statements into internal [`ast::Statement`]s — the
/// stored-procedure body. Uses the generic parser (the body holds plain data statements).
pub(crate) fn parse_statements(sql: &str) -> Result<Vec<ast::Statement>, Error> {
    let dialect = NusaParserDialect;
    let _exclusion_scope = exclusion::RewriteScope::enter(false);
    let tokens = embedded_tokens(sql)?;
    Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .with_tokens_with_locations(tokens)
        .parse_statements()
        .map_err(|e| Error::Syntax(e.to_string()))?
        .into_iter()
        .map(convert_statement)
        .collect()
}

/// The tokens of a body of statements written by a user (a procedure or NusaScript body), with an
/// `EXCLUDE` table constraint rewritten for the caller's [`exclusion::RewriteScope`], the way
/// [`parse`] treats a statement.
pub(super) fn embedded_tokens(sql: &str) -> Result<Vec<TokenWithSpan>, Error> {
    let mut tokens = Tokenizer::new(&NusaParserDialect, sql)
        .tokenize_with_location()
        .map_err(|e| Error::Syntax(e.to_string()))?;
    reject_control_names(tokens.iter().map(|t| &t.token))?;
    unique_index::refuse_forged_markers(&tokens)?;
    fk_set_columns::refuse_forged_marker(&tokens)?;
    rewrite_exclude_constraint(&mut tokens)?;
    unique_index::rewrite_conflict_where(&mut tokens);
    fk_set_columns::rewrite_set_columns(&mut tokens)?;
    Ok(tokens)
}

/// Whether `stmt` returns rows: a query, or a data statement with `RETURNING`.
const fn returns_rows(stmt: &ast::Statement) -> bool {
    match stmt {
        ast::Statement::Select(_) | ast::Statement::SetOperation(_) => true,
        ast::Statement::Insert(i) => !i.returning.is_empty(),
        ast::Statement::Update(u) => !u.returning.is_empty(),
        ast::Statement::Delete(d) => !d.returning.is_empty(),
        _ => false,
    }
}

/// Whether `stmt` is a statement a procedure body may contain: data statements, or a nested `CALL`
/// of another procedure (composition; bounded by the call-depth guard).
const fn is_procedure_body_statement(stmt: &ast::Statement) -> bool {
    matches!(
        stmt,
        ast::Statement::Insert(_)
            | ast::Statement::Update(_)
            | ast::Statement::Delete(_)
            | ast::Statement::Select(_)
            | ast::Statement::SetOperation(_)
            | ast::Statement::Call(_)
    )
}

/// Drive `CREATE [OR REPLACE] PROCEDURE name([p type, ...]) [LANGUAGE SQL] AS <body>`. The
/// body is a `$$…$$` or `'…'` block of `;`-separated data statements that reference call arguments
/// positionally as `$1`..`$n` (like a prepared statement); it is captured verbatim and validated.
fn parse_create_procedure(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::CREATE).map_err(syntax)?;
    let or_replace = parser.parse_keywords(&[Keyword::OR, Keyword::REPLACE]);
    parser.expect_keyword(Keyword::PROCEDURE).map_err(syntax)?;
    let (schema, name) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;

    let mut params = Vec::new();
    parser.expect_token(&Token::LParen).map_err(syntax)?;
    if !parser.consume_token(&Token::RParen) {
        loop {
            // Optional `IN` (default) / `OUT` / `INOUT` direction before the parameter name.
            let mode = parse_param_mode(&mut parser)?;
            let pname = fold_ident(&parser.parse_identifier().map_err(syntax)?);
            let ty = convert_data_type(&parser.parse_data_type().map_err(syntax)?)?;
            params.push(ast::ProcedureParam {
                name: pname,
                ty,
                mode,
            });
            if !parser.consume_token(&Token::Comma) {
                break;
            }
        }
        parser.expect_token(&Token::RParen).map_err(syntax)?;
    }
    // `$1..$n` in the body bind the input parameters (`IN` and `INOUT`, in order).
    let in_count = params.iter().filter(|p| p.mode.is_input()).count();

    if parser.parse_keyword(Keyword::LANGUAGE) {
        let lang = fold_ident(&parser.parse_identifier().map_err(syntax)?);
        if lang != "sql" {
            return unsupported("CREATE PROCEDURE supports only LANGUAGE SQL");
        }
    }
    parser.expect_keyword(Keyword::AS).map_err(syntax)?;
    let body = match parser.next_token().token {
        Token::SingleQuotedString(s) => s,
        Token::DollarQuotedString(dq) => dq.value,
        other => {
            return Err(Error::Syntax(format!(
                "expected a quoted procedure body after AS, found {other}"
            )));
        },
    };
    expect_statement_end(&mut parser)?;

    if is_script(&body) {
        // A NusaScript `BEGIN ... END` block: validate that it parses; parameter/variable
        // binding is checked when the procedure is called.
        parse_script(&body)?;
    } else {
        // A plain sequence of SQL data statements.
        let statements = parse_statements(&body)?;
        if statements.is_empty() {
            return unsupported("a procedure body must contain at least one statement");
        }
        // With output parameters, the last statement's first row is what `CALL` returns.
        if params.iter().any(|p| p.mode.is_output()) && !statements.last().is_some_and(returns_rows)
        {
            return Err(Error::Coded {
                message: "the last statement of a procedure with output parameters must return a \
                          row: a SELECT, or an INSERT, UPDATE or DELETE with RETURNING"
                    .to_owned(),
                sqlstate: "42P13",
            });
        }
        for stmt in &statements {
            if !is_procedure_body_statement(stmt) {
                return unsupported(
                    "a procedure body may contain only INSERT, UPDATE, DELETE, CALL, or SELECT \
                     statements",
                );
            }
            if crate::params::parameter_count(stmt) > in_count {
                return unsupported(
                    "a procedure body references more parameters than are declared IN",
                );
            }
        }
    }
    Ok(ast::Statement::CreateProcedure(ast::CreateProcedure {
        schema,
        name,
        or_replace,
        params,
        body,
    }))
}

/// Drive `DROP PROCEDURE [IF EXISTS] name`.
fn parse_drop_procedure(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::DROP).map_err(syntax)?;
    parser.expect_keyword(Keyword::PROCEDURE).map_err(syntax)?;
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let routines = parse_routine_refs(&mut parser)?;
    let cascade = parse_drop_behavior(&mut parser);
    expect_statement_end(&mut parser)?;
    Ok(ast::Statement::DropProcedure(ast::DropProcedure {
        routines,
        if_exists,
        cascade,
    }))
}

/// Drive `CALL name(arg, ...)`. Arguments are arbitrary expressions; the analyzer reduces
/// them to constants (each must bind a `$n` placeholder before the body is analyzed).
fn parse_call(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::CALL).map_err(syntax)?;
    let (schema, name) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
    let mut args = Vec::new();
    parser.expect_token(&Token::LParen).map_err(syntax)?;
    if !parser.consume_token(&Token::RParen) {
        loop {
            args.push(convert_expr(parser.parse_expr().map_err(syntax)?)?);
            if !parser.consume_token(&Token::Comma) {
                break;
            }
        }
        parser.expect_token(&Token::RParen).map_err(syntax)?;
    }
    expect_statement_end(&mut parser)?;
    Ok(ast::Statement::Call(ast::Call { schema, name, args }))
}

/// Recognize `CREATE [OR REPLACE] FUNCTION ...`; `None` if not a `CREATE FUNCTION`.
fn recognize_create_function(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let mut words = sql.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("create") {
        return None;
    }
    let mut w = words.next()?;
    if w.eq_ignore_ascii_case("or") {
        if !words.next()?.eq_ignore_ascii_case("replace") {
            return None;
        }
        w = words.next()?;
    }
    w.eq_ignore_ascii_case("function")
        .then(|| parse_create_function(sql))
}

/// Recognize `DROP FUNCTION [IF EXISTS] name`.
fn recognize_drop_function(sql: &str) -> Option<Result<ast::Statement, Error>> {
    starts_with_two(sql, "drop", "function").then(|| parse_drop_function(sql))
}

/// Recognize an anonymous `DO [LANGUAGE ...] $$ body $$` block.
fn recognize_do(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let mut words = sql.split_whitespace();
    words
        .next()?
        .eq_ignore_ascii_case("do")
        .then(|| parse_do(sql))
}

/// Drive `DO [LANGUAGE lang] <body>` — an anonymous code block. The body is a quoted (usually
/// dollar-quoted) string with the same grammar as a procedure body (a NusaScript `BEGIN ... END`
/// block, or a plain statement sequence); it runs once with no parameters, so it cannot reference
/// `$n`. `LANGUAGE` is accepted and ignored.
fn parse_do(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;
    // Consume the leading `DO` word (recognized above); it is not a reserved keyword.
    let _do = parser.next_token();
    if parser.parse_keyword(Keyword::LANGUAGE) {
        let _lang = parser.parse_identifier().map_err(syntax)?;
    }
    let body = match parser.next_token().token {
        Token::SingleQuotedString(s) => s,
        Token::DollarQuotedString(dq) => dq.value,
        other => {
            return Err(Error::Syntax(format!(
                "expected a quoted DO block body, found {other}"
            )));
        },
    };
    expect_statement_end(&mut parser)?;

    // Validate the body parses (same grammar as a procedure body), so a syntax error surfaces at
    // parse time rather than mid-execution.
    if is_script(&body) {
        parse_script(&body)?;
    } else {
        let statements = parse_statements(&body)?;
        if statements.is_empty() {
            return unsupported("a DO block body must contain at least one statement");
        }
    }
    Ok(ast::Statement::Do(body))
}

/// Drive `CREATE [OR REPLACE] FUNCTION name(p type, ...) RETURNS type [LANGUAGE SQL] AS <body>`.
/// The body must be a `SELECT` with a single scalar projection and no `FROM`. When that expression
/// is all it holds, it is inlined (with `$1..$n` replaced by the call arguments) at each call site;
/// a body with other clauses runs in full for each call.
fn parse_create_function(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::CREATE).map_err(syntax)?;
    let or_replace = parser.parse_keywords(&[Keyword::OR, Keyword::REPLACE]);
    parser.expect_keyword(Keyword::FUNCTION).map_err(syntax)?;
    let (schema, name) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;

    let mut params = Vec::new();
    parser.expect_token(&Token::LParen).map_err(syntax)?;
    if !parser.consume_token(&Token::RParen) {
        loop {
            if parse_param_mode(&mut parser)? != ast::ParamMode::In {
                return unsupported(
                    "an OUT or INOUT parameter of a function (a function returns one value)",
                );
            }
            let pname = fold_ident(&parser.parse_identifier().map_err(syntax)?);
            let ty = convert_data_type(&parser.parse_data_type().map_err(syntax)?)?;
            params.push(ast::ProcedureParam {
                name: pname,
                ty,
                mode: ast::ParamMode::In,
            });
            if !parser.consume_token(&Token::Comma) {
                break;
            }
        }
        parser.expect_token(&Token::RParen).map_err(syntax)?;
    }

    parser.expect_keyword(Keyword::RETURNS).map_err(syntax)?;
    // `RETURNS trigger` names the trigger pseudo-type — a function so declared is meant to be run by
    // a `CREATE TRIGGER ... EXECUTE FUNCTION`, which discards the returned row. The engine never
    // materializes the type, so it keeps an inert `TEXT` placeholder and the catalog records that
    // the declaration said `trigger`.
    let returns_trigger = parser.parse_keyword(Keyword::TRIGGER);
    let return_type = if returns_trigger {
        ColumnType::Text
    } else {
        convert_data_type(&parser.parse_data_type().map_err(syntax)?)?
    };

    // `LANGUAGE <lang>` and `AS <body>` may appear in either order after `RETURNS` (the reference
    // engine writes `LANGUAGE` last); collect them in a small loop. `LANGUAGE` defaults to SQL.
    let mut language: Option<ast::FunctionLanguage> = None;
    let mut body: Option<String> = None;
    let mut attributes = FunctionAttributeClauses::default();
    loop {
        if attributes.parse_one(&mut parser)? {
            continue;
        }
        if parser.parse_keyword(Keyword::LANGUAGE) {
            if language.is_some() {
                return unsupported("CREATE FUNCTION with a repeated LANGUAGE clause");
            }
            let lang = fold_ident(&parser.parse_identifier().map_err(syntax)?);
            language = Some(match lang.as_str() {
                "sql" => ast::FunctionLanguage::Sql,
                // `plpgsql` is accepted as a surface alias for the NusaScript procedural language.
                "plpgsql" | "nusascript" => ast::FunctionLanguage::NusaScript,
                _ => {
                    return unsupported(
                        "CREATE FUNCTION supports LANGUAGE SQL or the NusaScript procedural language",
                    );
                },
            });
        } else if parser.parse_keyword(Keyword::AS) {
            if body.is_some() {
                return unsupported("CREATE FUNCTION with a repeated body");
            }
            body = Some(match parser.next_token().token {
                Token::SingleQuotedString(s) => s,
                Token::DollarQuotedString(dq) => dq.value,
                other => {
                    return Err(Error::Syntax(format!(
                        "expected a quoted function body after AS, found {other}"
                    )));
                },
            });
        } else {
            break;
        }
    }
    expect_statement_end(&mut parser)?;
    let Some(body) = body else {
        return unsupported("CREATE FUNCTION requires an `AS <body>`");
    };
    let language = language.unwrap_or(ast::FunctionLanguage::Sql);
    validate_function_body(language, &body, params.len())?;
    Ok(ast::Statement::CreateFunction(ast::CreateFunction {
        schema,
        name,
        or_replace,
        params,
        return_type,
        returns_trigger,
        language,
        body,
        attributes: attributes.declared,
    }))
}

/// The attribute clauses of a `CREATE FUNCTION`, read in any order between its `RETURNS` type and
/// the end of the statement, and which of them were given (each may be given once).
#[derive(Default)]
struct FunctionAttributeClauses {
    declared: ast::FunctionAttributes,
    /// The kinds of clause given so far, one bit each (`VOLATILITY`, `NULL_INPUT`, ...).
    given: u8,
}

impl FunctionAttributeClauses {
    const VOLATILITY: u8 = 1;
    const NULL_INPUT: u8 = 2;
    const LEAKPROOF: u8 = 4;
    const SECURITY: u8 = 8;
    const PARALLEL: u8 = 16;

    /// Read one attribute clause at the parser's position, returning whether there was one.
    ///
    /// `IMMUTABLE`, `STABLE` and `VOLATILE` set the volatility; `STRICT` and `RETURNS NULL ON NULL
    /// INPUT` make the function strict and `CALLED ON NULL INPUT` keeps it from being so;
    /// `NOT LEAKPROOF`, `[EXTERNAL] SECURITY INVOKER` and `PARALLEL { SAFE | RESTRICTED | UNSAFE }`
    /// are accepted and change nothing (a function is never treated as leakproof, it always runs
    /// with the caller's rights, and statements do not run in parallel workers). `LEAKPROOF` and
    /// `SECURITY DEFINER` are refused (`0A000`). A clause of a kind already given is `42601`.
    fn parse_one(&mut self, parser: &mut Parser) -> Result<bool, Error> {
        let Some(word) = peek_unquoted_word(parser, 0) else {
            return Ok(false);
        };
        let second = peek_unquoted_word(parser, 1);
        let volatility = match word.as_str() {
            "immutable" => Some(ast::FunctionVolatility::Immutable),
            "stable" => Some(ast::FunctionVolatility::Stable),
            "volatile" => Some(ast::FunctionVolatility::Volatile),
            _ => None,
        };
        if let Some(volatility) = volatility {
            self.once(Self::VOLATILITY)?;
            let _ = parser.next_token();
            self.declared.volatility = volatility;
            return Ok(true);
        }
        let strict = match (word.as_str(), second.as_deref()) {
            ("strict", _) => Some((1, true)),
            ("returns", Some("null")) => Some((5, true)),
            ("called", Some("on")) => Some((4, false)),
            _ => None,
        };
        if let Some((words, strict)) = strict {
            self.once(Self::NULL_INPUT)?;
            let expected: &[&str] = match words {
                1 => &["strict"],
                5 => &["returns", "null", "on", "null", "input"],
                _ => &["called", "on", "null", "input"],
            };
            expect_words(parser, expected)?;
            self.declared.strict = strict;
            return Ok(true);
        }
        match (word.as_str(), second.as_deref()) {
            ("leakproof", _) => {
                unsupported("a LEAKPROOF function (a user function is never treated as leakproof)")
            },
            ("not", Some("leakproof")) => {
                self.once(Self::LEAKPROOF)?;
                expect_words(parser, &["not", "leakproof"])?;
                Ok(true)
            },
            ("external" | "security", _) => {
                self.once(Self::SECURITY)?;
                if word == "external" {
                    let _ = parser.next_token();
                }
                expect_words(parser, &["security"])?;
                match peek_unquoted_word(parser, 0).as_deref() {
                    Some("invoker") => {
                        let _ = parser.next_token();
                        Ok(true)
                    },
                    Some("definer") => unsupported(
                        "SECURITY DEFINER (a function always runs with the rights of its caller)",
                    ),
                    _ => Err(Error::Syntax(
                        "expected INVOKER or DEFINER after SECURITY".to_owned(),
                    )),
                }
            },
            ("parallel", _) => {
                self.once(Self::PARALLEL)?;
                let _ = parser.next_token();
                match peek_unquoted_word(parser, 0).as_deref() {
                    Some("safe" | "restricted" | "unsafe") => {
                        let _ = parser.next_token();
                        Ok(true)
                    },
                    _ => Err(Error::Syntax(
                        "PARALLEL must be SAFE, RESTRICTED or UNSAFE".to_owned(),
                    )),
                }
            },
            _ => Ok(false),
        }
    }

    /// Mark the kind of clause `kind` as given, refusing a second one (`42601`).
    fn once(&mut self, kind: u8) -> Result<(), Error> {
        if self.given & kind != 0 {
            return Err(Error::Syntax("conflicting or redundant options".to_owned()));
        }
        self.given |= kind;
        Ok(())
    }
}

/// The `n`th token ahead as an unquoted word folded to lowercase, or `None` when it is not one.
fn peek_unquoted_word(parser: &Parser, n: usize) -> Option<String> {
    match parser.peek_nth_token_ref(n).token {
        sqlparser::tokenizer::Token::Word(ref word) if word.quote_style.is_none() => {
            Some(word.value.to_lowercase())
        },
        _ => None,
    }
}

/// Consume the unquoted words `words`, in order, or fail with a syntax error.
fn expect_words(parser: &mut Parser, words: &[&str]) -> Result<(), Error> {
    for word in words {
        if peek_unquoted_word(parser, 0).as_deref() != Some(*word) {
            return Err(Error::Syntax(format!(
                "expected {} in a function attribute",
                word.to_uppercase()
            )));
        }
        let _ = parser.next_token();
    }
    Ok(())
}

/// Validate a `CREATE FUNCTION` body against its language at creation time, so a malformed body is a
/// CREATE-time error rather than one surfacing only at the first call. A `SQL` body must be a
/// `SELECT` of a single scalar expression with no `FROM` that references at most the declared
/// parameters and takes no `LIMIT` or `OFFSET` from one; a NusaScript body must be a
/// `BEGIN ... END` block that parses.
fn validate_function_body(
    language: ast::FunctionLanguage,
    body: &str,
    param_count: usize,
) -> Result<(), Error> {
    match language {
        ast::FunctionLanguage::Sql => {
            let ast::Statement::Select(select) = parse(body)? else {
                return unsupported("a SQL function body must be a `SELECT <expr>` statement");
            };
            if select.from.is_some()
                || select.projection.len() != 1
                || !matches!(
                    select.projection.first(),
                    Some(ast::SelectItem::Expr { .. })
                )
            {
                return unsupported(
                    "a SQL function body must be `SELECT <expr>`: a single scalar expression with no FROM",
                );
            }
            if let Some(refusal) = sql_function_body_refusal(&select) {
                return unsupported(refusal);
            }
            if crate::params::parameter_count(&ast::Statement::Select(select)) > param_count {
                return unsupported("a function body references more parameters than are declared");
            }
            Ok(())
        },
        ast::FunctionLanguage::NusaScript => {
            if !script::is_script(body) {
                return unsupported("a procedural function body must be a `BEGIN ... END` block");
            }
            script::parse_script(body)?;
            Ok(())
        },
    }
}

/// What the body `select` of a SQL function holds that such a body cannot, if anything.
///
/// A `LIMIT` or `OFFSET` that takes its count from a parameter: each call runs the body with the
/// arguments in its expressions, and a row count is not one. A data-modifying statement in its
/// `WITH` clause: a call of a SQL function is an expression, evaluated wherever the function is
/// called, a row policy, a view or a `SELECT` among them, and a call does not write (a procedure
/// does). A locking clause, and `FETCH ... WITH TIES` with no `ORDER BY`, which a body run as a
/// scalar subquery cannot take.
pub(crate) fn sql_function_body_refusal(select: &ast::Select) -> Option<&'static str> {
    if select.limit_param.is_some() || select.offset_param.is_some() {
        return Some("a SQL function body cannot take its LIMIT or OFFSET from a parameter");
    }
    if select
        .with
        .iter()
        .any(|cte| matches!(cte.body, ast::CteBody::Modifying(_)))
    {
        return Some(
            "a SQL function body cannot modify data: its WITH clause holds an INSERT, UPDATE, \
             DELETE or MERGE (a procedure can)",
        );
    }
    if select.lock.is_some() {
        return Some("a SQL function body cannot lock rows with FOR UPDATE or FOR SHARE");
    }
    if select.limit_with_ties && select.order_by.is_empty() {
        return Some("a SQL function body cannot use FETCH ... WITH TIES without ORDER BY");
    }
    None
}

/// Recognize `ALTER <kind> [IF EXISTS] name [(argument types)] OWNER TO role`: the statement is
/// claimed only when the word right after the object's name (and a routine's argument list) is
/// `OWNER`, so `ALTER TABLE t RENAME COLUMN owner TO x` and the like reach the generic parser.
fn recognize_alter_owner(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let first = sql.split_whitespace().next()?;
    if !first.eq_ignore_ascii_case("alter") {
        return None;
    }
    parse_alter_owner(sql)
}

/// Drive `ALTER <kind> [IF EXISTS] name OWNER TO role`. A routine's argument-type list is accepted
/// and skipped, as `DROP FUNCTION` skips it: a routine is identified by its name alone. `None` when
/// the statement is some other `ALTER`.
fn parse_alter_owner(sql: &str) -> Option<Result<ast::Statement, Error>> {
    use sqlparser::keywords::Keyword;

    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .ok()?;
    parser.expect_keyword(Keyword::ALTER).ok()?;
    let kind = match parser
        .expect_one_of_keywords(&[
            Keyword::TABLE,
            Keyword::VIEW,
            Keyword::MATERIALIZED,
            Keyword::SEQUENCE,
            Keyword::FUNCTION,
            Keyword::PROCEDURE,
            Keyword::TYPE,
            Keyword::DOMAIN,
            Keyword::SCHEMA,
        ])
        .ok()?
    {
        Keyword::TABLE => ast::OwnedKind::Table,
        Keyword::VIEW => ast::OwnedKind::View,
        Keyword::MATERIALIZED => {
            parser.expect_keyword(Keyword::VIEW).ok()?;
            ast::OwnedKind::MaterializedView
        },
        Keyword::SEQUENCE => ast::OwnedKind::Sequence,
        Keyword::FUNCTION => ast::OwnedKind::Function,
        Keyword::PROCEDURE => ast::OwnedKind::Procedure,
        Keyword::TYPE => ast::OwnedKind::Type,
        Keyword::DOMAIN => ast::OwnedKind::Domain,
        _ => ast::OwnedKind::Schema,
    };
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    if matches!(kind, ast::OwnedKind::Function | ast::OwnedKind::Procedure) {
        // The argument list is read as a signature; a statement that is not an `OWNER TO` one is
        // left to the other recognizers whatever its list holds.
        let routine = match parse_routine_ref(&mut parser) {
            Ok(routine) => routine,
            Err(e) => {
                return owner_follows_list(sql).then_some(Err(e));
            },
        };
        if !parser.parse_keyword(Keyword::OWNER) {
            return None;
        }
        return Some(finish_alter_routine_owner(
            &mut parser,
            kind,
            routine,
            if_exists,
        ));
    }
    let object = parser.parse_object_name(false).ok()?;
    if !parser.parse_keyword(Keyword::OWNER) {
        return None;
    }
    Some(finish_alter_owner(&mut parser, kind, &object, if_exists))
}

/// Whether `ALTER FUNCTION | PROCEDURE name (...)` is followed by `OWNER`: the token after the
/// argument list's closing parenthesis.
fn owner_follows_list(sql: &str) -> bool {
    use sqlparser::keywords::Keyword;
    use sqlparser::tokenizer::Token;
    let dialect = NusaParserDialect;
    let Ok(mut parser) = Parser::new(&dialect).try_with_sql(sql) else {
        return false;
    };
    let mut depth = 0u32;
    loop {
        match parser.next_token().token {
            Token::LParen => depth += 1,
            Token::RParen if depth == 1 => {
                return parser.parse_keyword(Keyword::OWNER);
            },
            Token::RParen => depth = depth.saturating_sub(1),
            Token::EOF => return false,
            _ => {},
        }
    }
}

/// [`finish_alter_owner`] for a function or procedure, which keeps its argument list.
fn finish_alter_routine_owner(
    parser: &mut Parser<'_>,
    kind: ast::OwnedKind,
    routine: ast::RoutineRef,
    if_exists: bool,
) -> Result<ast::Statement, Error> {
    let object = sql::ObjectName::from(
        routine
            .schema
            .iter()
            .chain(std::iter::once(&routine.name))
            .map(|part| sql::Ident::with_quote('"', part.as_str()))
            .collect::<Vec<_>>(),
    );
    let mut statement = finish_alter_owner(parser, kind, &object, if_exists)?;
    if let ast::Statement::AlterOwner(ao) = &mut statement {
        ao.schema.clone_from(&routine.schema);
        ao.name.clone_from(&routine.name);
        ao.routine = Some(routine);
    }
    Ok(statement)
}

/// The rest of [`parse_alter_owner`], after `OWNER`: `TO role` and the end of the statement.
fn finish_alter_owner(
    parser: &mut Parser<'_>,
    kind: ast::OwnedKind,
    object: &sql::ObjectName,
    if_exists: bool,
) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Word;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let (schema, name) = match kind {
        ast::OwnedKind::Table
        | ast::OwnedKind::View
        | ast::OwnedKind::MaterializedView
        | ast::OwnedKind::Sequence
        | ast::OwnedKind::Function
        | ast::OwnedKind::Procedure => table_ref_name(object)?,
        ast::OwnedKind::Type => (None, type_ref_name(object, "a type")?),
        ast::OwnedKind::Domain => (None, type_ref_name(object, "a domain")?),
        ast::OwnedKind::Schema => (None, object_name(object)?),
    };
    parser.expect_keyword(Keyword::TO).map_err(syntax)?;
    let new_owner = match parser.peek_token().token {
        Token::Word(Word {
            keyword: Keyword::CURRENT_USER | Keyword::CURRENT_ROLE,
            quote_style: None,
            ..
        }) => {
            parser.next_token();
            ast::RoleSpec::CurrentUser
        },
        Token::Word(Word {
            keyword: Keyword::SESSION_USER,
            quote_style: None,
            ..
        }) => {
            parser.next_token();
            ast::RoleSpec::SessionUser
        },
        _ => ast::RoleSpec::Named(fold_ident(&parser.parse_identifier().map_err(syntax)?)),
    };
    expect_statement_end(parser)?;
    Ok(ast::Statement::AlterOwner(ast::AlterOwner {
        kind,
        schema,
        name,
        if_exists,
        new_owner,
        routine: None,
    }))
}

/// Drive `DROP FUNCTION [IF EXISTS] name`.
fn parse_drop_function(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::DROP).map_err(syntax)?;
    parser.expect_keyword(Keyword::FUNCTION).map_err(syntax)?;
    let if_exists = parser.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let routines = parse_routine_refs(&mut parser)?;
    let cascade = parse_drop_behavior(&mut parser);
    expect_statement_end(&mut parser)?;
    Ok(ast::Statement::DropFunction(ast::DropFunction {
        routines,
        if_exists,
        cascade,
    }))
}

/// An optional `IN` / `OUT` / `INOUT` before a parameter; `IN` when none is written. `VARIADIC`
/// is refused: no routine takes a variable number of arguments.
fn parse_param_mode(parser: &mut Parser) -> Result<ast::ParamMode, Error> {
    use sqlparser::tokenizer::Token;
    let Token::Word(word) = parser.peek_token().token else {
        return Ok(ast::ParamMode::In);
    };
    if word.quote_style.is_some() {
        return Ok(ast::ParamMode::In);
    }
    let mode = match word.value.to_ascii_lowercase().as_str() {
        "in" => ast::ParamMode::In,
        "out" => ast::ParamMode::Out,
        "inout" => ast::ParamMode::InOut,
        "variadic" => return unsupported("a VARIADIC parameter"),
        _ => return Ok(ast::ParamMode::In),
    };
    // The words are also valid parameter names: one is a mode only when a parameter name and a type
    // follow it, not a type alone (`out int` is a parameter named `out`).
    let after = parser.peek_nth_token(1).token;
    let after_next = parser.peek_nth_token(2).token;
    let type_only = matches!(after, Token::Comma | Token::RParen)
        || (matches!(after, Token::Word(_)) && matches!(after_next, Token::Comma | Token::RParen));
    if type_only {
        return Ok(ast::ParamMode::In);
    }
    parser.next_token();
    Ok(mode)
}

/// A comma-separated list of routines, each `[schema.]name [( [mode] [name] type, ... )]`, as
/// `DROP FUNCTION` / `DROP PROCEDURE` and `GRANT ... ON FUNCTION` name them.
pub(crate) fn parse_routine_refs(parser: &mut Parser) -> Result<Vec<ast::RoutineRef>, Error> {
    use sqlparser::tokenizer::Token;
    let mut out = Vec::new();
    loop {
        out.push(parse_routine_ref(parser)?);
        if !parser.consume_token(&Token::Comma) {
            return Ok(out);
        }
    }
}

/// The mode an entry of a routine's argument list is written with, `IN` when none is. In a list
/// every entry ends with a type, so a mode word followed by more than `,` or `)` is the mode
/// (`OUT int`), whatever name or type follows it.
fn parse_signature_mode(parser: &mut Parser) -> Result<ast::ParamMode, Error> {
    use sqlparser::tokenizer::Token;
    let Token::Word(word) = parser.peek_token().token else {
        return Ok(ast::ParamMode::In);
    };
    if word.quote_style.is_some() {
        return Ok(ast::ParamMode::In);
    }
    let mode = match word.value.to_ascii_lowercase().as_str() {
        "in" => ast::ParamMode::In,
        "out" => ast::ParamMode::Out,
        "inout" => ast::ParamMode::InOut,
        "variadic" => return unsupported("a VARIADIC parameter"),
        _ => return Ok(ast::ParamMode::In),
    };
    if matches!(parser.peek_nth_token(1).token, Token::Comma | Token::RParen) {
        return Ok(ast::ParamMode::In);
    }
    parser.next_token();
    Ok(mode)
}

/// One routine, `[schema.]name [( [mode] [name] type, ... )]`. The types are read as a signature
/// lists them ([`ddl::signature_type`]); the input parameters' (`IN`, `INOUT`, or no mode) are the
/// ones that identify a function, and a procedure is identified by them or by the whole list.
pub(crate) fn parse_routine_ref(parser: &mut Parser) -> Result<ast::RoutineRef, Error> {
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;
    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let (schema, name) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
    let mut out_written = false;
    let (arg_types, all_types) = if parser.consume_token(&Token::LParen) {
        let (mut inputs, mut all) = (Vec::new(), Vec::new());
        if !parser.consume_token(&Token::RParen) {
            loop {
                let mode = parse_signature_mode(parser)?;
                let first = parser.parse_data_type().map_err(syntax)?;
                // `name type`: the first word was the parameter's name.
                let ty = if matches!(parser.peek_token().token, Token::Comma | Token::RParen) {
                    first
                } else {
                    parser.parse_data_type().map_err(syntax)?
                };
                let ty = ddl::signature_type(&ty)?;
                if mode.is_input() {
                    inputs.push(ty);
                } else {
                    out_written = true;
                }
                all.push(ty);
                if !parser.consume_token(&Token::Comma) {
                    break;
                }
            }
            parser.expect_token(&Token::RParen).map_err(syntax)?;
        }
        (Some(inputs), Some(all))
    } else {
        (None, None)
    };
    Ok(ast::RoutineRef {
        schema,
        name,
        arg_types,
        all_types,
        out_written,
    })
}

/// An optional `CASCADE` (`true`) or `RESTRICT` (the default, `false`) after a `DROP`.
fn parse_drop_behavior(parser: &mut Parser) -> bool {
    use sqlparser::keywords::Keyword;
    if parser.parse_keyword(Keyword::CASCADE) {
        return true;
    }
    let _ = parser.parse_keyword(Keyword::RESTRICT);
    false
}

/// Convert a `CALL name(args)` parsed by the generic parser (sqlparser models it as a `Function`)
/// into [`ast::Call`] — used when a `CALL` appears inside a procedure body.
fn convert_call_statement(func: sql::Function) -> Result<ast::Statement, Error> {
    let (schema, name) = table_ref_name(&func.name)?;
    let mut args = Vec::new();
    if let sql::FunctionArguments::List(list) = func.args {
        for arg in list.args {
            match arg {
                sql::FunctionArg::Unnamed(sql::FunctionArgExpr::Expr(e)) => {
                    args.push(convert_expr(e)?);
                },
                _ => return unsupported("CALL argument must be a plain expression"),
            }
        }
    }
    Ok(ast::Statement::Call(ast::Call { schema, name, args }))
}

/// Parse a standalone boolean expression — a policy `USING`/`WITH CHECK` predicate stored as SQL —
/// into the internal [`ast::Expr`], so it can be re-analyzed against the target table.
pub(crate) fn parse_expression(sql: &str) -> Result<ast::Expr, Error> {
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;
    let expr = parser.parse_expr().map_err(syntax)?;
    if !matches!(parser.peek_token().token, Token::EOF | Token::SemiColon) {
        return unsupported("a policy predicate must be a single expression");
    }
    convert_expr(expr)
}

/// Recognize a `COMMENT ON ...` statement (or `EXPLAIN COMMENT ON ...`) and hand it to
/// [`parse_comment_on`]. Returns `None` for any other statement so it falls through to the
/// generic parser. The first-word scan allocates nothing.
fn recognize_comment(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim_start();
    let mut words = trimmed.split_whitespace();
    let first = words.next()?;
    if first.eq_ignore_ascii_case("comment") {
        return Some(parse_comment_on(trimmed));
    }
    // `EXPLAIN COMMENT ON ...` wraps the comment statement (mirrors `EXPLAIN VACUUM`).
    if first.eq_ignore_ascii_case("explain")
        && words
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case("comment"))
    {
        let rest = trimmed[first.len()..].trim_start();
        return Some(
            parse_comment_on(rest).map(|stmt| {
                ast::Statement::Explain(Box::new(stmt), ast::ExplainOptions::default())
            }),
        );
    }
    None
}

/// Parse `COMMENT ON <object> IS {'text' | NULL}`, where `<object>` is one of `TABLE`,
/// `COLUMN`, `CONSTRAINT ... ON`, `TRIGGER ... ON`, `INDEX`, `FUNCTION`, `PROCEDURE`, `VIEW`,
/// `MATERIALIZED VIEW`, `SCHEMA`, `SEQUENCE`, `TYPE` or `DOMAIN`.
///
/// `sqlparser` 0.51 tokenizes the `COMMENT` keyword but does not model the statement-level
/// grammar, so we drive a `sqlparser` [`Parser`] manually, reusing its tokenizer and
/// object-name handling (quoted identifiers, schema qualification) rather than splitting strings.
fn parse_comment_on(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::COMMENT).map_err(syntax)?;
    parser.expect_keyword(Keyword::ON).map_err(syntax)?;

    let target = parse_comment_target(&mut parser)?;

    parser.expect_keyword(Keyword::IS).map_err(syntax)?;
    let comment = if parser.parse_keyword(Keyword::NULL) {
        None // `IS NULL` clears any existing comment
    } else {
        match parser.next_token().token {
            Token::SingleQuotedString(s) => Some(s),
            other => {
                return Err(Error::Syntax(format!(
                    "expected a string literal or NULL after IS, found {other}"
                )));
            },
        }
    };

    // Reject trailing content so the surface stays honest and single-statement (matching `parse`).
    loop {
        match parser.next_token().token {
            Token::EOF => break,
            Token::SemiColon => {}, // a trailing `;` terminates the single statement
            other => return Err(Error::Syntax(format!("unexpected trailing token: {other}"))),
        }
    }
    Ok(ast::Statement::CommentOn(ast::CommentOn {
        target,
        comment,
    }))
}

/// The object of a `COMMENT ON` statement, up to (not including) its `IS`.
fn parse_comment_target(parser: &mut Parser<'_>) -> Result<ast::CommentTarget, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    // `name ON [schema.]table`, shared by CONSTRAINT and TRIGGER.
    let named_on_table =
        |parser: &mut Parser<'_>| -> Result<(String, Option<String>, String), Error> {
            let name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
            parser.expect_keyword(Keyword::ON).map_err(syntax)?;
            let (schema, table) =
                table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
            Ok((name, schema, table))
        };
    let target = if parser.parse_keyword(Keyword::TABLE) {
        let (schema, table) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
        ast::CommentTarget::Table { schema, table }
    } else if parser.parse_keyword(Keyword::COLUMN) {
        let name = parser.parse_object_name(false).map_err(syntax)?;
        let (schema, table, column) = table_and_column(&name)?;
        ast::CommentTarget::Column {
            schema,
            table,
            column,
        }
    } else if parser.parse_keyword(Keyword::CONSTRAINT) {
        let (name, schema, table) = named_on_table(parser)?;
        ast::CommentTarget::Constraint {
            name,
            schema,
            table,
        }
    } else if parser.parse_keyword(Keyword::TRIGGER) {
        let (name, schema, table) = named_on_table(parser)?;
        ast::CommentTarget::Trigger {
            name,
            schema,
            table,
        }
    } else if parser.parse_keyword(Keyword::INDEX) {
        let (schema, name) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
        ast::CommentTarget::Index { schema, name }
    } else if parser.parse_keyword(Keyword::FUNCTION) {
        ast::CommentTarget::Function(parse_routine_ref(parser)?)
    } else if parser.parse_keyword(Keyword::PROCEDURE) {
        ast::CommentTarget::Procedure(parse_routine_ref(parser)?)
    } else if parser.parse_keywords(&[Keyword::MATERIALIZED, Keyword::VIEW]) {
        let (schema, name) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
        ast::CommentTarget::MaterializedView { schema, name }
    } else if parser.parse_keyword(Keyword::VIEW) {
        let (schema, name) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
        ast::CommentTarget::View { schema, name }
    } else if parser.parse_keyword(Keyword::SCHEMA) {
        let name = fold_ident(&parser.parse_identifier().map_err(syntax)?);
        ast::CommentTarget::Schema { name }
    } else if parser.parse_keyword(Keyword::SEQUENCE) {
        let (schema, name) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;
        ast::CommentTarget::Sequence { schema, name }
    } else if parser.parse_keyword(Keyword::TYPE) {
        let name = type_ref_name(&parser.parse_object_name(false).map_err(syntax)?, "a type")?;
        ast::CommentTarget::Type { name }
    } else if parser.parse_keyword(Keyword::DOMAIN) {
        let name = type_ref_name(
            &parser.parse_object_name(false).map_err(syntax)?,
            "a domain",
        )?;
        ast::CommentTarget::Domain { name }
    } else {
        return unsupported(
            "COMMENT ON supports TABLE, COLUMN, CONSTRAINT, INDEX, TRIGGER, FUNCTION, PROCEDURE, \
             VIEW, MATERIALIZED VIEW, SCHEMA, SEQUENCE, TYPE and DOMAIN targets",
        );
    };
    Ok(target)
}

/// Recognize a leading `COPY` so we can hand-parse it (see [`parse_copy_stmt`]).
fn recognize_copy(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let trimmed = sql.trim_start();
    if trimmed
        .split_whitespace()
        .next()?
        .eq_ignore_ascii_case("copy")
    {
        return Some(parse_copy_stmt(trimmed));
    }
    None
}

/// Parse `COPY table [(cols)] {FROM STDIN | TO STDOUT} [WITH (opts)]`.
///
/// Driven through a `sqlparser` [`Parser`] (reusing its tokenizer + object-name handling) rather
/// than the statement grammar, which expects an inline data block for `FROM STDIN`. Only the
/// streaming STDIN/STDOUT forms are accepted.
fn parse_copy_stmt(sql: &str) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let dialect = NusaParserDialect;
    let mut parser = Parser::new(&dialect)
        .with_recursion_limit(crate::parser::SQL_RECURSION_LIMIT)
        .try_with_sql(sql)
        .map_err(syntax)?;

    parser.expect_keyword(Keyword::COPY).map_err(syntax)?;

    // `COPY (<query>) TO STDOUT`: a parenthesized query source in place of a table. Detected by the
    // leading `(` (a table name never starts with one).
    if parser.peek_token().token == Token::LParen {
        return parse_copy_query_to(&mut parser, syntax);
    }

    let (schema, table) = table_ref_name(&parser.parse_object_name(false).map_err(syntax)?)?;

    let columns = if parser.consume_token(&Token::LParen) {
        let cols = parser
            .parse_comma_separated(Parser::parse_identifier)
            .map_err(syntax)?;
        parser.expect_token(&Token::RParen).map_err(syntax)?;
        cols.iter().map(fold_ident).collect()
    } else {
        Vec::new()
    };

    let direction = if parser.parse_keyword(Keyword::FROM) {
        ast::CopyDirection::From
    } else if parser.parse_keyword(Keyword::TO) {
        ast::CopyDirection::To
    } else {
        return unsupported("COPY requires FROM or TO");
    };

    // STDIN / STDOUT arrive as a bare word; match it against the direction.
    let stream = match parser.next_token().token {
        Token::Word(w) => w.value.to_ascii_uppercase(),
        // A quoted path is a file target — only the streaming forms are supported.
        Token::SingleQuotedString(_) => {
            return unsupported(
                "COPY only supports STDIN / STDOUT; file and program targets are not supported",
            );
        },
        other => {
            return Err(Error::Syntax(format!(
                "expected STDIN or STDOUT, found {other}"
            )));
        },
    };
    match (direction, stream.as_str()) {
        (ast::CopyDirection::From, "STDIN") | (ast::CopyDirection::To, "STDOUT") => {},
        (ast::CopyDirection::From, _) => return unsupported("COPY FROM only supports STDIN"),
        (ast::CopyDirection::To, _) => return unsupported("COPY TO only supports STDOUT"),
    }

    let format = parse_copy_options(&mut parser)?;

    // Reject trailing content so the surface stays single-statement (matching `parse`).
    loop {
        match parser.next_token().token {
            Token::EOF => break,
            Token::SemiColon => {},
            other => return Err(Error::Syntax(format!("unexpected trailing token: {other}"))),
        }
    }
    Ok(ast::Statement::Copy(ast::Copy {
        schema,
        table,
        columns,
        query: None,
        direction,
        format,
    }))
}

/// Parse `COPY (<query>) TO STDOUT [WITH (opts)]` — the `(` has been peeked but not consumed. Only the
/// `TO STDOUT` direction is valid for a query source.
fn parse_copy_query_to(
    parser: &mut Parser,
    syntax: impl Fn(sqlparser::parser::ParserError) -> Error,
) -> Result<ast::Statement, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::tokenizer::Token;

    parser.expect_token(&Token::LParen).map_err(&syntax)?;
    let query = parser.parse_query().map_err(&syntax)?;
    parser.expect_token(&Token::RParen).map_err(&syntax)?;

    if !parser.parse_keyword(Keyword::TO) {
        return unsupported("COPY (query) supports only TO STDOUT");
    }
    match parser.next_token().token {
        Token::Word(w) if w.value.eq_ignore_ascii_case("STDOUT") => {},
        _ => return unsupported("COPY (query) supports only TO STDOUT"),
    }

    let format = parse_copy_options(parser)?;
    loop {
        match parser.next_token().token {
            Token::EOF => break,
            Token::SemiColon => {},
            other => return Err(Error::Syntax(format!("unexpected trailing token: {other}"))),
        }
    }
    let select = convert_select(*query)?;
    Ok(ast::Statement::Copy(ast::Copy {
        schema: None,
        table: String::new(),
        columns: Vec::new(),
        query: Some(Box::new(select)),
        direction: ast::CopyDirection::To,
        format,
    }))
}

/// Parse the optional `[WITH] [BINARY] ( FORMAT {text|csv|binary}, DELIMITER 'c', NULL 's',
/// HEADER [bool], QUOTE 'c', ESCAPE 'c' )` tail. Options may appear in any order; `DELIMITER`/`NULL` default to the
/// chosen format's convention (`\t`/`\N` for text, `,`/empty for CSV) when omitted.
fn parse_copy_options(parser: &mut Parser) -> Result<ast::CopyFormat, Error> {
    use sqlparser::keywords::Keyword;
    use sqlparser::parser::ParserError;
    use sqlparser::tokenizer::Token;

    let syntax = |e: ParserError| Error::Syntax(e.to_string());
    let mut kind = ast::CopyFormatKind::Text;
    let mut delimiter: Option<char> = None;
    let mut null: Option<String> = None;
    let mut header = false;
    let mut quote: Option<char> = None;
    let mut escape: Option<char> = None;

    let _ = parser.parse_keyword(Keyword::WITH);
    // The older keyword spelling of the binary format: `... FROM STDIN [WITH] BINARY`.
    if parser.parse_keyword(Keyword::BINARY) {
        kind = ast::CopyFormatKind::Binary;
    }
    if parser.consume_token(&Token::LParen) {
        loop {
            let key = match parser.next_token().token {
                Token::Word(w) => w.value.to_ascii_uppercase(),
                other => {
                    return Err(Error::Syntax(format!(
                        "expected a COPY option, found {other}"
                    )));
                },
            };
            match key.as_str() {
                "FORMAT" => {
                    let name = match parser.next_token().token {
                        Token::Word(w) => w.value,
                        other => {
                            return Err(Error::Syntax(format!("expected a format name, {other}")));
                        },
                    };
                    kind = if name.eq_ignore_ascii_case("text") {
                        ast::CopyFormatKind::Text
                    } else if name.eq_ignore_ascii_case("csv") {
                        ast::CopyFormatKind::Csv
                    } else if name.eq_ignore_ascii_case("binary") {
                        ast::CopyFormatKind::Binary
                    } else {
                        return Err(Error::InvalidStatement(format!(
                            "COPY format `{name}` is not recognized (text, csv, binary)"
                        )));
                    };
                },
                "DELIMITER" => delimiter = Some(copy_single_char(parser)?),
                "NULL" => null = Some(copy_string(parser)?),
                "HEADER" => header = copy_optional_bool(parser),
                "QUOTE" => quote = Some(copy_single_char(parser)?),
                "ESCAPE" => escape = Some(copy_single_char(parser)?),
                other => {
                    return Err(Error::InvalidStatement(format!(
                        "unsupported COPY option `{other}` (FORMAT, DELIMITER, NULL, HEADER, QUOTE, ESCAPE)"
                    )));
                },
            }
            if !parser.consume_token(&Token::Comma) {
                break;
            }
        }
        parser.expect_token(&Token::RParen).map_err(syntax)?;
    }

    // QUOTE / ESCAPE describe CSV quoting; the text format has none.
    if kind == ast::CopyFormatKind::Text && (quote.is_some() || escape.is_some()) {
        return unsupported("COPY QUOTE / ESCAPE are only available with FORMAT csv");
    }

    match kind {
        ast::CopyFormatKind::Binary => binary_copy_format(
            delimiter.is_some() || null.is_some() || header || quote.is_some() || escape.is_some(),
        ),
        ast::CopyFormatKind::Text => Ok(ast::CopyFormat {
            kind,
            delimiter: delimiter.unwrap_or('\t'),
            null: null.unwrap_or_else(|| "\\N".to_owned()),
            header,
            quote: '"',
            escape: '"',
        }),
        ast::CopyFormatKind::Csv => {
            let delimiter = delimiter.unwrap_or(',');
            let quote = quote.unwrap_or('"');
            let escape = escape.unwrap_or(quote);
            // The field separator and the quote must be distinguishable.
            if delimiter == quote {
                return Err(Error::Syntax(
                    "COPY delimiter and quote must be different".to_owned(),
                ));
            }
            Ok(ast::CopyFormat {
                kind,
                delimiter,
                null: null.unwrap_or_default(),
                header,
                quote,
                escape,
            })
        },
    }
}

/// The format of a binary `COPY`. `text_options` says whether the statement gave any of the text
/// and CSV options, which the binary format has no use for (no delimiters, NULL marker, header line,
/// or quoting) and refuses.
fn binary_copy_format(text_options: bool) -> Result<ast::CopyFormat, Error> {
    if text_options {
        return Err(Error::InvalidStatement(
            "COPY DELIMITER, NULL, HEADER, QUOTE and ESCAPE cannot be used with FORMAT binary"
                .to_owned(),
        ));
    }
    Ok(ast::CopyFormat {
        kind: ast::CopyFormatKind::Binary,
        ..ast::CopyFormat::default()
    })
}

/// Read a single-quoted string option value (e.g. `NULL '...'`).
fn copy_string(parser: &mut Parser) -> Result<String, Error> {
    use sqlparser::tokenizer::Token;
    match parser.next_token().token {
        Token::SingleQuotedString(s) => Ok(s),
        other => Err(Error::Syntax(format!(
            "expected a quoted string, found {other}"
        ))),
    }
}

/// Read a single-quoted, single-character option value (e.g. `DELIMITER ','`).
fn copy_single_char(parser: &mut Parser) -> Result<char, Error> {
    let s = copy_string(parser)?;
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(c),
        _ => Err(Error::Syntax(
            "DELIMITER must be a single character".to_owned(),
        )),
    }
}

/// Read an optional boolean after `HEADER`; a bare `HEADER` means `true`.
fn copy_optional_bool(parser: &mut Parser) -> bool {
    use sqlparser::tokenizer::Token;
    if let Token::Word(w) = parser.peek_token().token {
        let v = w.value.to_ascii_lowercase();
        if v == "true" || v == "on" {
            parser.next_token();
            return true;
        }
        if v == "false" || v == "off" {
            parser.next_token();
            return false;
        }
    }
    true
}

/// Split a `COMMENT ON COLUMN` object name into `(schema, table, column)`. The column must be
/// spelled `table.column` or `schema.table.column`; a bare `column` has no table to resolve
/// against.
fn table_and_column(name: &sql::ObjectName) -> Result<(Option<String>, String, String), Error> {
    match name.0.as_slice() {
        [table, column] => Ok((None, fold_part(table)?, fold_part(column)?)),
        [schema, table, column] => Ok((
            Some(fold_part(schema)?),
            fold_part(table)?,
            fold_part(column)?,
        )),
        _ => unsupported(
            "COMMENT ON COLUMN requires a table-qualified column name (table.column or \
             schema.table.column)",
        ),
    }
}

/// Reject any SQL construct the parser does not model.
fn unsupported<T>(what: &str) -> Result<T, Error> {
    Err(Error::Unsupported(what.to_owned()))
}

/// Convert a `DECLARE ... CURSOR FOR <query>` into [`ast::Statement::DeclareCursor`]. Only the cursor
/// form is accepted (a variable/`RESULTSET`/exception `DECLARE`, a binary cursor, or a multi-name
/// declaration is rejected rather than silently reinterpreted).
fn convert_declare_cursor(stmts: Vec<sql::Declare>) -> Result<ast::Statement, Error> {
    let [declare] = <[sql::Declare; 1]>::try_from(stmts)
        .map_err(|_| Error::Unsupported("only a single-cursor DECLARE is supported".to_owned()))?;
    if !matches!(declare.declare_type, Some(sql::DeclareType::Cursor)) {
        return unsupported("only DECLARE ... CURSOR is supported (a variable DECLARE is not)");
    }
    let [cursor_name] = declare.names.as_slice() else {
        return unsupported("a cursor DECLARE names exactly one cursor");
    };
    if declare.binary == Some(true) {
        return unsupported("DECLARE BINARY CURSOR is not supported");
    }
    let Some(query) = declare.for_query else {
        return unsupported("DECLARE CURSOR requires a FOR <query> clause");
    };
    // A `WITH` query keeps its common table expressions on the `SELECT`; a set operation is read
    // through a derived table, which keeps its `ORDER BY` and `LIMIT`.
    let query = match query::convert_query(*query)? {
        ast::Statement::Select(select) => select,
        ast::Statement::SetOperation(set_op) => dml::select_all_from(set_op),
        _ => return unsupported("a cursor over a query that is not a SELECT"),
    };
    // A cursor reads rows; a `WITH` that changes data would run its change when the cursor is
    // declared, whether or not it is ever fetched.
    if modifies_data(&query.with)
        || matches!(&query.from, Some(from) if from.base.set_op.as_ref().is_some_and(|op| modifies_data(&op.with)))
    {
        return unsupported("DECLARE CURSOR must not contain data-modifying statements in WITH");
    }
    Ok(ast::Statement::DeclareCursor(ast::DeclareCursor {
        name: fold_ident(cursor_name),
        scroll: declare.scroll == Some(true),
        hold: declare.hold == Some(true),
        query: Box::new(query),
    }))
}

/// Whether one of `with`'s common table expressions changes data (`INSERT`, `UPDATE`, `DELETE`).
fn modifies_data(with: &[ast::Cte]) -> bool {
    with.iter()
        .any(|cte| matches!(cte.body, ast::CteBody::Modifying(_)))
}

/// Convert a `FETCH <direction> [FROM | IN] name` into [`ast::Statement::FetchCursor`]. The
/// `FROM`/`IN` position keyword is cosmetic; `FETCH ... INTO` (writing rows into a target) is not
/// modelled.
fn convert_fetch(
    name: &sql::Ident,
    direction: sql::FetchDirection,
    into: Option<&sql::ObjectName>,
) -> Result<ast::Statement, Error> {
    if into.is_some() {
        return unsupported("FETCH ... INTO is not supported");
    }
    Ok(ast::Statement::FetchCursor(ast::FetchCursor {
        name: fold_ident(name),
        direction: convert_fetch_direction(direction)?,
        is_move: false,
    }))
}

/// The integer count of a `FETCH`/`ABSOLUTE`/`RELATIVE` direction.
fn fetch_count(value: &sql::ValueWithSpan) -> Result<i64, Error> {
    match &value.value {
        sql::Value::Number(n, _) => n.parse::<i64>().map_err(|_| {
            Error::InvalidStatement(format!("FETCH count `{n}` is not a valid integer"))
        }),
        other => Err(Error::InvalidStatement(format!(
            "FETCH count must be an integer, found `{other}`"
        ))),
    }
}

/// Convert sqlparser's fetch direction into [`ast::FetchDir`].
fn convert_fetch_direction(direction: sql::FetchDirection) -> Result<ast::FetchDir, Error> {
    use sql::FetchDirection as F;
    Ok(match direction {
        F::Count { limit } => ast::FetchDir::Count(fetch_count(&limit)?),
        F::Next => ast::FetchDir::Next,
        F::Prior => ast::FetchDir::Prior,
        F::First => ast::FetchDir::First,
        F::Last => ast::FetchDir::Last,
        F::Absolute { limit } => ast::FetchDir::Absolute(fetch_count(&limit)?),
        F::Relative { limit } => ast::FetchDir::Relative(fetch_count(&limit)?),
        F::All => ast::FetchDir::All,
        F::Forward { limit } => {
            ast::FetchDir::Forward(limit.as_ref().map(fetch_count).transpose()?)
        },
        F::ForwardAll => ast::FetchDir::ForwardAll,
        F::Backward { limit } => {
            ast::FetchDir::Backward(limit.as_ref().map(fetch_count).transpose()?)
        },
        F::BackwardAll => ast::FetchDir::BackwardAll,
    })
}

/// Recognize `FETCH [<direction>] [FROM | IN] name` and `MOVE` with the same shape.
///
/// The direction is one of `NEXT`, `PRIOR`, `FIRST`, `LAST`, `ABSOLUTE n`, `RELATIVE n`, `n`, `ALL`,
/// `FORWARD [n | ALL]` or `BACKWARD [n | ALL]`, and every count may carry a sign. With no direction
/// the statement means `NEXT`. The cursor name is always the last word, so the `FROM`/`IN` keyword
/// may be left out. Returns `None` for any statement that does not start with either keyword.
fn recognize_fetch_or_move(sql: &str) -> Option<Result<ast::Statement, Error>> {
    let head: String = sql
        .trim_start()
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect();
    let is_move = head.eq_ignore_ascii_case("move");
    if !is_move && !head.eq_ignore_ascii_case("fetch") {
        return None;
    }
    Some(parse_fetch_or_move(sql, is_move))
}

/// The words that start a `FETCH`/`MOVE` direction.
const DIRECTION_WORDS: [&str; 9] = [
    "next", "prior", "first", "last", "absolute", "relative", "all", "forward", "backward",
];

/// Parse a statement [`recognize_fetch_or_move`] accepted. See there for the grammar.
fn parse_fetch_or_move(sql: &str, is_move: bool) -> Result<ast::Statement, Error> {
    let keyword = if is_move { "MOVE" } else { "FETCH" };
    let mut tokens: Vec<Token> = Tokenizer::new(&NusaParserDialect, sql)
        .tokenize()
        .map_err(|e| Error::Syntax(e.to_string()))?
        .into_iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    while matches!(tokens.last(), Some(Token::SemiColon)) {
        tokens.pop();
    }
    let is_word = |t: &Token, kw: &str| matches!(t, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(kw));
    if !is_move && tokens.iter().any(|t| is_word(t, "into")) {
        return unsupported("FETCH ... INTO is not supported");
    }
    // The first token is the statement keyword and the last one names the cursor.
    let (name, mut direction) = match tokens.split_last() {
        Some((last @ Token::Word(w), [_, between @ ..]))
            if !is_word(last, "from") && !is_word(last, "in") =>
        {
            let name = if w.quote_style.is_some() {
                w.value.clone()
            } else {
                w.value.to_lowercase()
            };
            (name, between)
        },
        _ => return Err(Error::Syntax(format!("{keyword} requires a cursor name"))),
    };
    if let Some((last, rest)) = direction.split_last()
        && (is_word(last, "from") || is_word(last, "in"))
    {
        direction = rest;
    } else if let Some(Token::Word(w)) = tokens.last()
        && w.quote_style.is_none()
        && DIRECTION_WORDS
            .iter()
            .any(|kw| w.value.eq_ignore_ascii_case(kw))
    {
        // `FETCH NEXT` names no cursor: a direction word is a name only after FROM/IN or quoted.
        return Err(Error::Syntax(format!("{keyword} requires a cursor name")));
    }
    Ok(ast::Statement::FetchCursor(ast::FetchCursor {
        name,
        direction: fetch_direction_from_tokens(direction, keyword)?,
        is_move,
    }))
}

/// The direction part of a `FETCH`/`MOVE` (the tokens between the keyword and `FROM`/`IN`).
fn fetch_direction_from_tokens(tokens: &[Token], keyword: &str) -> Result<ast::FetchDir, Error> {
    let word = |t: &Token| match t {
        Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_lowercase()),
        _ => None,
    };
    let Some((first, rest)) = tokens.split_first() else {
        return Ok(ast::FetchDir::Next);
    };
    let bad = || Error::Syntax(format!("unrecognized {keyword} direction"));
    let Some(first_word) = word(first) else {
        return Ok(ast::FetchDir::Count(signed_count(tokens, keyword)?));
    };
    let rest_word = rest.first().and_then(word);
    Ok(match (first_word.as_str(), rest.is_empty()) {
        ("next", true) => ast::FetchDir::Next,
        ("prior", true) => ast::FetchDir::Prior,
        ("first", true) => ast::FetchDir::First,
        ("last", true) => ast::FetchDir::Last,
        ("all", true) => ast::FetchDir::All,
        ("absolute", false) => ast::FetchDir::Absolute(signed_count(rest, keyword)?),
        ("relative", false) => ast::FetchDir::Relative(signed_count(rest, keyword)?),
        ("forward", true) => ast::FetchDir::Forward(None),
        ("backward", true) => ast::FetchDir::Backward(None),
        ("forward", false) if rest.len() == 1 && rest_word.as_deref() == Some("all") => {
            ast::FetchDir::ForwardAll
        },
        ("backward", false) if rest.len() == 1 && rest_word.as_deref() == Some("all") => {
            ast::FetchDir::BackwardAll
        },
        ("forward", false) => ast::FetchDir::Forward(Some(signed_count(rest, keyword)?)),
        ("backward", false) => ast::FetchDir::Backward(Some(signed_count(rest, keyword)?)),
        _ => return Err(bad()),
    })
}

/// A `FETCH`/`MOVE` count: an integer literal with an optional leading `+` or `-`.
fn signed_count(tokens: &[Token], keyword: &str) -> Result<i64, Error> {
    let (negative, digits) = match tokens {
        [Token::Number(n, _)] | [Token::Plus, Token::Number(n, _)] => (false, n),
        [Token::Minus, Token::Number(n, _)] => (true, n),
        _ => {
            return Err(Error::Syntax(format!("{keyword} expects an integer count")));
        },
    };
    let text = if negative {
        format!("-{digits}")
    } else {
        digits.clone()
    };
    text.parse::<i64>().map_err(|_| {
        Error::InvalidStatement(format!("{keyword} count `{text}` is not a valid integer"))
    })
}

/// Convert a `CLOSE {name | ALL}` into [`ast::Statement::CloseCursor`].
fn convert_close(cursor: sql::CloseCursor) -> ast::Statement {
    ast::Statement::CloseCursor(match cursor {
        sql::CloseCursor::All => ast::CloseTarget::All,
        sql::CloseCursor::Specific { name } => ast::CloseTarget::Name(fold_ident(&name)),
    })
}

/// The deepest a statement's text may nest (its expressions, subqueries and set operations
/// together), estimated by a flat scan of its tokens before anything is built from it.
///
/// Analysis, planning and execution check the stack as they recurse ([`crate::stack`]), so a
/// statement nested deeper than its stack holds is refused there. This bound is for what the
/// generic parser builds without recursing (a left-deep operator chain) and later code takes apart
/// with one recursive step per level where no check runs, such as dropping the parsed tree: it
/// keeps that depth far below what any stack would have to hold.
const MAX_STATEMENT_NESTING_DEPTH: usize = 1000;

/// The deepest a NusaScript block may nest (its control blocks and the expressions in them), as
/// [`MAX_STATEMENT_NESTING_DEPTH`] is for a statement.
const MAX_SCRIPT_NESTING_DEPTH: usize = 2000;

/// How deep the generic parser's own recursion may go, for every statement, routine body and
/// stored definition it parses: above what the nesting bounds above let through, so they decide,
/// and on a stack the parser extends as it needs.
pub(crate) const SQL_RECURSION_LIMIT: usize = 4 * MAX_SCRIPT_NESTING_DEPTH;

/// One open-bracket level while scanning for nesting depth. The spine depth reached here is
/// `base + chain + operand`.
struct NestLevel {
    /// What opened this level, and so what may close it.
    opener: Opener,
    /// The spine depth just outside this bracket level (everything enclosing it).
    base: usize,
    /// Low-precedence connective steps chained at this level (`AND`/`OR`/`UNION`/...): each extends
    /// the spine and begins a fresh operand, so a wide `a = 1 AND b = 2 AND ...` counts one level per
    /// condition, not two.
    chain: usize,
    /// The depth of the operand currently being built (comparisons, arithmetic, casts, nested
    /// brackets). Reset by a connective and by a sibling separator (comma, or CASE's WHEN/THEN/ELSE).
    operand: usize,
}

/// What opened a [`NestLevel`]: a close only ends a level of its own kind, so a close the scan saw
/// no opener for never takes away a level something else opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opener {
    /// The statement or block itself, never closed.
    Base,
    /// `(`, `[` or `{`, closed by its bracket.
    Bracket,
    /// `CASE`, or a NusaScript block (`BEGIN`, `IF`, `LOOP`), closed by `END`.
    End,
}

impl NestLevel {
    /// The spine depth reached at this level so far.
    const fn depth(&self) -> usize {
        self.base + self.chain + self.operand
    }
}

/// A token that adds an AST level when it is not a word, bracket, or comma: every operator symbol
/// (`+ - * / :: = < > || -> @> ~ ...`, and a bare `:`, which is the JSON-access operator and nests
/// left-deep like `::`). Leaves that also arrive as non-word tokens (numbers, string literals, `.`,
/// `;`, `\\`, placeholders, whitespace, EOF) do not — note `.` (compound identifiers) is a flat list,
/// not per-token nesting. Unlisted tokens count as operators, so a token variant added by a future
/// `sqlparser` can only make the estimate more conservative, never let a deep tree through.
const fn token_adds_depth(token: &Token) -> bool {
    !matches!(
        token,
        Token::EOF
            | Token::Whitespace(_)
            | Token::Number(..)
            | Token::Char(_)
            | Token::SingleQuotedString(_)
            | Token::DoubleQuotedString(_)
            | Token::TripleSingleQuotedString(_)
            | Token::TripleDoubleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::DoubleQuotedByteStringLiteral(_)
            | Token::TripleSingleQuotedByteStringLiteral(_)
            | Token::TripleDoubleQuotedByteStringLiteral(_)
            | Token::SingleQuotedRawStringLiteral(_)
            | Token::DoubleQuotedRawStringLiteral(_)
            | Token::TripleSingleQuotedRawStringLiteral(_)
            | Token::TripleDoubleQuotedRawStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::HexStringLiteral(_)
            | Token::Placeholder(_)
            | Token::Period
            | Token::SemiColon
            | Token::Backslash
    )
}

/// Push a new bracket- or `CASE`-level whose spine sits one above the current operand position, or
/// reject if that would exceed `limit`.
fn nest_push(stack: &mut Vec<NestLevel>, opener: Opener, limit: usize) -> Result<(), Error> {
    let base = stack.last().map_or(0, NestLevel::depth) + 1;
    if base > limit {
        return Err(Error::NestingTooDeep { limit });
    }
    stack.push(NestLevel {
        opener,
        base,
        chain: 0,
        operand: 0,
    });
    Ok(())
}

/// Pop a level `opener` opened, carrying the closed sub-tree's depth into the enclosing operand so a
/// value that becomes the left operand of a following operator keeps its depth. A close that does
/// not match the open level (an unmatched `)` or `END`, which the real parser will reject, or the
/// `END` of a block the scan did not see open) is a no-op: it never takes away a level it did not
/// open, so the estimate stays an upper bound.
fn nest_pop(stack: &mut Vec<NestLevel>, opener: Opener) {
    if stack.last().is_some_and(|top| top.opener == opener) {
        let subtree = stack.pop().map_or(0, |l| l.depth());
        if let Some(parent) = stack.last_mut() {
            let anchor = parent.base + parent.chain;
            parent.operand = parent.operand.max(subtree.saturating_sub(anchor));
        }
    }
}

/// Reject a statement whose structural nesting exceeds [`MAX_STATEMENT_NESTING_DEPTH`], in one flat O(n) token
/// pass with no recursion of its own. The running estimate is a safe upper bound on the AST depth.
/// Brackets AND `CASE ... END` nest with a stack: opening pushes a level one above the current
/// operand, and closing carries the closed sub-tree's depth into the enclosing operand (so a
/// left-deep `(a) + b + c`, and a `CASE` nested inside a `THEN`/`ELSE` arm, are both counted). A
/// low-precedence connective (`AND`/`OR`/`UNION`/...) extends the spine and starts a fresh operand;
/// every other operator or nesting keyword deepens the current operand; and a sibling separator
/// (comma, or CASE's `WHEN`/`THEN`/`ELSE`, which begin a new arm at the CASE level) resets it.
/// Over-counting is safe: it only rejects sooner, and the cap keeps a wide margin over any real
/// query.
fn reject_excessive_nesting(sql: &str) -> Result<(), Error> {
    reject_excessive_nesting_in(sql, Nesting::Statement)
}

/// What [`reject_excessive_nesting_in`] reads: a statement, or a NusaScript block, whose `BEGIN`,
/// `IF` and `LOOP` blocks nest like `CASE` and whose statements a `;` separates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nesting {
    Statement,
    Script,
}

/// Refuse a NusaScript block nested deeper than [`MAX_SCRIPT_NESTING_DEPTH`] (its control blocks and the
/// expressions in them together), as [`reject_excessive_nesting`] does for a statement, with
/// `54001` naming the block. The block's `tokens` are checked before they are parsed, so a block
/// of any depth is refused rather than built, walked or run; they are the tokens the parse reads,
/// so a routine called many times is not tokenized twice per call.
pub(super) fn reject_excessive_script_nesting(tokens: &[TokenWithSpan]) -> Result<(), Error> {
    let significant: Vec<&Token> = tokens
        .iter()
        .map(|t| &t.token)
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    reject_excessive_nesting_of(&significant, Nesting::Script).map_err(|e| match e {
        Error::NestingTooDeep { limit } => Error::ValueNestingTooDeep {
            what: "NusaScript",
            limit,
        },
        other => other,
    })
}

/// What the word at `at` of a NusaScript block does to its nesting.
enum BlockWord {
    /// Opens a block: `BEGIN`, an `IF` that begins a statement (see [`starts_statement`]; the `IF`
    /// of an embedded statement's `IF [NOT] EXISTS` never does), or the `LOOP` of a `WHILE` or
    /// `FOR`, whose condition or range before it is then done with (`ends_header`), as an `IF`'s
    /// condition is at `THEN`.
    Opens { ends_header: bool },
    /// Names the block the `END` before it closed (`END IF`, `END LOOP`, `END CASE`): opens nothing.
    Closed,
    /// Any other word, read as in a statement.
    Other,
}

/// Read the word at `at` among the `significant` tokens of a NusaScript block (see [`BlockWord`]).
fn block_word(significant: &[&Token], at: usize) -> BlockWord {
    let word = |at: usize| match significant.get(at) {
        Some(Token::Word(w)) if w.quote_style.is_none() => Some(w),
        _ => None,
    };
    let Some(w) = word(at) else {
        return BlockWord::Other;
    };
    let after_end = at > 0 && word(at - 1).is_some_and(|w| w.keyword == Keyword::END);
    let is_loop = w.value.eq_ignore_ascii_case("loop");
    match w.keyword {
        Keyword::IF | Keyword::CASE if after_end => BlockWord::Closed,
        _ if is_loop && after_end => BlockWord::Closed,
        _ if is_loop => BlockWord::Opens { ends_header: true },
        Keyword::BEGIN => BlockWord::Opens { ends_header: false },
        // `IF NOT cond THEN` and `IF EXISTS (...) THEN` open a block like any `IF` statement; the
        // `IF` of `DROP TABLE IF EXISTS t` follows the object it names, never a statement's start.
        Keyword::IF if starts_statement(significant, at) => BlockWord::Opens { ends_header: false },
        _ => BlockWord::Other,
    }
}

/// Whether the word at `at` among the `significant` tokens of a NusaScript block begins one of its
/// statements: it is the first token, or follows a `;` or a word a list of statements follows
/// (`BEGIN`, `THEN`, `ELSE`, `LOOP`).
fn starts_statement(significant: &[&Token], at: usize) -> bool {
    match at.checked_sub(1).and_then(|before| significant.get(before)) {
        None | Some(Token::SemiColon) => true,
        Some(Token::Word(w)) if w.quote_style.is_none() => {
            matches!(w.keyword, Keyword::BEGIN | Keyword::THEN | Keyword::ELSE)
                || w.value.eq_ignore_ascii_case("loop")
        },
        _ => false,
    }
}

/// [`reject_excessive_nesting`] over a statement's text.
fn reject_excessive_nesting_in(sql: &str, nesting: Nesting) -> Result<(), Error> {
    let tokens = Tokenizer::new(&GenericDialect {}, sql)
        .tokenize()
        .map_err(|e| Error::Syntax(e.to_string()))?;
    // The tokens without whitespace, so a script keyword can be read with its neighbors.
    let significant: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    reject_excessive_nesting_of(&significant, nesting)
}

/// [`reject_excessive_nesting`] over the `significant` (non-whitespace) tokens of a statement or of
/// a NusaScript block (see [`Nesting`]).
#[allow(
    clippy::too_many_lines,
    reason = "one flat token loop with an arm per kind of token; splitting it would scatter the \
              nesting rules it applies"
)]
fn reject_excessive_nesting_of(significant: &[&Token], nesting: Nesting) -> Result<(), Error> {
    let mut stack = vec![NestLevel {
        opener: Opener::Base,
        base: 0,
        chain: 0,
        operand: 0,
    }];
    let script = nesting == Nesting::Script;
    let limit = if script {
        MAX_SCRIPT_NESTING_DEPTH
    } else {
        MAX_STATEMENT_NESTING_DEPTH
    };
    let too_deep = || Error::NestingTooDeep { limit };
    // A sibling begins: a new operand at this level.
    let reset = |stack: &mut Vec<NestLevel>| {
        if let Some(top) = stack.last_mut() {
            top.chain = 0;
            top.operand = 0;
        }
    };
    for (at, token) in significant.iter().enumerate() {
        match *token {
            Token::LParen | Token::LBracket | Token::LBrace => {
                nest_push(&mut stack, Opener::Bracket, limit)?;
            },
            Token::RParen | Token::RBracket | Token::RBrace => {
                nest_pop(&mut stack, Opener::Bracket);
            },
            Token::Comma => reset(&mut stack),
            // A script's statements follow one another at the level of the block they are in.
            Token::SemiColon if script => reset(&mut stack),
            // A script's control blocks nest like `CASE`; the word after an `END` opens nothing.
            Token::Word(_)
                if script && matches!(block_word(significant, at), BlockWord::Closed) => {},
            Token::Word(_)
                if script && let BlockWord::Opens { ends_header } = block_word(significant, at) =>
            {
                if ends_header {
                    reset(&mut stack);
                }
                nest_push(&mut stack, Opener::End, limit)?;
            },
            Token::Word(w) if w.quote_style.is_none() => match w.keyword {
                // `CASE ... END` nests like a bracket: its arm expressions (and any `CASE` nested in
                // one) sit a level under it, so a `THEN`/`ELSE`-nested `CASE` chain is counted rather
                // than slipping past a per-level reset. A stray `END` (e.g. `END` as `COMMIT`) with
                // only the base level open is a no-op.
                Keyword::CASE => nest_push(&mut stack, Opener::End, limit)?,
                Keyword::END => nest_pop(&mut stack, Opener::End),
                // Sibling separators between CASE arms reset the level like a comma, and so does a
                // clause that never continues an expression: it begins a sibling of what came
                // before it (a join's table and its condition, each later clause of a query).
                Keyword::WHEN
                | Keyword::THEN
                | Keyword::ELSE
                | Keyword::JOIN
                | Keyword::ON
                | Keyword::WHERE
                | Keyword::GROUP
                | Keyword::HAVING
                | Keyword::ORDER
                | Keyword::LIMIT
                | Keyword::OFFSET => reset(&mut stack),
                // Low-precedence connectives extend the spine and begin a fresh operand.
                Keyword::AND
                | Keyword::OR
                | Keyword::XOR
                | Keyword::UNION
                | Keyword::INTERSECT
                | Keyword::EXCEPT => {
                    if let Some(top) = stack.last_mut() {
                        top.chain += 1;
                        top.operand = 0;
                        if top.depth() > limit {
                            return Err(too_deep());
                        }
                    }
                },
                // Other nesting keywords deepen the current operand. This list mirrors the keyword
                // operators sqlparser's `parse_infix`/`parse_prefix` recognise (the ones that
                // continue an expression by consuming another operand); a clause/statement keyword
                // (`FROM`, `JOIN`, ...) instead ends the current expression, so it correctly adds no
                // depth. Revisit on a sqlparser upgrade. (`ANY`/`ALL`/`SOME` are not counted: as a
                // set-op modifier they add nothing, and as a quantified comparison the comparison
                // operator and the bracketed operand already count.)
                Keyword::NOT
                | Keyword::BETWEEN
                | Keyword::LIKE
                | Keyword::ILIKE
                | Keyword::SIMILAR
                | Keyword::RLIKE
                | Keyword::REGEXP
                | Keyword::IN
                | Keyword::IS
                | Keyword::CAST
                | Keyword::TRY_CAST
                | Keyword::SAFE_CAST
                | Keyword::EXISTS
                | Keyword::OVERLAPS
                | Keyword::COLLATE
                | Keyword::INTERVAL
                | Keyword::AT
                | Keyword::OPERATOR
                | Keyword::NOTNULL
                | Keyword::MEMBER => {
                    if let Some(top) = stack.last_mut() {
                        top.operand += 1;
                        if top.depth() > limit {
                            return Err(too_deep());
                        }
                    }
                },
                // Identifiers, literals spelled as words, and statement/clause keywords are leaves.
                _ => {},
            },
            other if token_adds_depth(other) => {
                if let Some(top) = stack.last_mut() {
                    top.operand += 1;
                    if top.depth() > limit {
                        return Err(too_deep());
                    }
                }
            },
            _ => {},
        }
    }
    Ok(())
}

/// Reject identifier tokens outside NusaDB's documented surface (follow-up).
///
/// Parsing uses `GenericDialect` (required for the grammar extensions NusaDB models — see the
/// module docs), but its tokenizer admits identifiers NusaDB does not: unquoted identifiers led by
/// `@`/`#` or containing non-ASCII letters, and delimited identifiers quoted with anything other
/// than `"` (e.g. backtick). This restores the tokenize-time rejection the documented surface
/// promises, by validating every word token against [`NusaDialect`]'s rules — the single source of
/// truth for the identifier surface. Keywords are ASCII and pass trivially; string/number/parameter
/// tokens are not `Word`s and are unaffected. Tokenising here is independent of the later parse
/// (one extra cheap tokenizer pass per statement; `parse` is not a per-row path).
fn reject_widened_lexicon(sql: &str) -> Result<(), Error> {
    let tokens = Tokenizer::new(&GenericDialect {}, sql)
        .tokenize()
        .map_err(|e| Error::Syntax(e.to_string()))?;
    reject_control_names(tokens.iter())?;
    for token in &tokens {
        let Token::Word(word) = token else { continue };
        match word.quote_style {
            None => {
                let mut chars = word.value.chars();
                // `GenericDialect` also reads `#` and `@` inside a word, so `payload#>'{a}'` comes
                // out as the word `payload#`; the parse itself ends the identifier there and reads
                // the operator. Only a word that starts with them (`@t`, `#x`) is an identifier
                // outside the surface.
                let ok = chars
                    .next()
                    .is_some_and(|c| NusaDialect.is_identifier_start(c))
                    && chars.all(|c| NusaDialect.is_identifier_part(c) || c == '#' || c == '@');
                if !ok {
                    return unsupported(&format!(
                        "identifier `{}` outside NusaDB's surface \
                         (unquoted identifiers are ASCII letters/digits/`_`/`$`)",
                        word.value
                    ));
                }
            },
            // NusaDB documents only the standard double-quote delimiter for quoted identifiers.
            Some('"') => {},
            Some(quote) => {
                return unsupported(&format!(
                    "{quote}-quoted identifier `{}`; NusaDB quotes identifiers with double quotes",
                    word.value
                ));
            },
        }
    }
    Ok(())
}

/// Refuse a quoted identifier among `tokens` that holds a control character (a NUL, a line break,
/// a tab or any other) where it may name something new: anywhere in a statement from its `CREATE`
/// on, in an `ALTER` statement after its `ADD`, or after the `TO` of its `RENAME`, and as the table
/// a `SELECT ... INTO` makes. No object, role or schema is named so from now on, as a name starting
/// with a NUL is how the stored records of routines mark a schema that is never read. A name an
/// earlier release let hold one can still be read, written, renamed and dropped; a definition that
/// names it is refused until it is renamed.
fn reject_control_names<'t>(tokens: impl IntoIterator<Item = &'t Token>) -> Result<(), Error> {
    /// Where a `SELECT ... INTO` statement is in naming the table it makes.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Into {
        /// Not at its target.
        No,
        /// Past `INTO`, before the next part of the target's name.
        Part,
        /// Past a part of the target's name.
        Named,
    }
    let refuse = |value: &str| -> Result<(), Error> {
        if value.chars().any(char::is_control) {
            return Err(Error::Coded {
                message: format!(
                    "invalid name {value:?}: an identifier may not hold a control character"
                ),
                sqlstate: "42602",
            });
        }
        Ok(())
    };
    let (mut creating, mut altering, mut renaming, mut naming) = (false, false, false, false);
    let (mut start, mut selecting, mut into) = (true, false, Into::No);
    let mut previous: Option<Keyword> = None;
    for token in tokens {
        let Token::Word(word) = token else {
            match token {
                Token::SemiColon => {
                    (creating, altering, renaming, naming) = (false, false, false, false);
                    (start, selecting, into) = (true, false, Into::No);
                    previous = None;
                },
                Token::Period if into == Into::Named => into = Into::Part,
                Token::Whitespace(_) => {},
                _ if into == Into::Named => into = Into::No,
                _ => {},
            }
            continue;
        };
        let keyword = word.quote_style.is_none().then_some(word.keyword);
        if start {
            selecting = matches!(keyword, Some(Keyword::SELECT | Keyword::WITH));
            start = false;
        }
        match into {
            Into::Part
                if !matches!(
                    keyword,
                    Some(Keyword::TEMP | Keyword::TEMPORARY | Keyword::TABLE | Keyword::UNLOGGED)
                ) =>
            {
                refuse(&word.value)?;
                into = Into::Named;
                continue;
            },
            Into::Named => into = Into::No,
            _ => {},
        }
        if let Some(keyword) = keyword {
            match keyword {
                Keyword::CREATE => creating = true,
                Keyword::ALTER => altering = true,
                Keyword::RENAME if altering => renaming = true,
                Keyword::TO if renaming => naming = true,
                Keyword::ADD if altering => naming = true,
                Keyword::INTO
                    if selecting && !matches!(previous, Some(Keyword::INSERT | Keyword::MERGE)) =>
                {
                    into = Into::Part;
                },
                _ => {},
            }
            previous = Some(keyword);
            continue;
        }
        previous = None;
        if creating || naming {
            refuse(&word.value)?;
        }
    }
    Ok(())
}

/// Reject the non-standard wildcard decorations (`EXCEPT`/`EXCLUDE`/`REPLACE`/`RENAME`/`ILIKE`) that
/// `GenericDialect` parses but NusaDB does not model (follow-up). Previously they were
/// silently dropped — turning `SELECT * EXCEPT (a)` into a bare `SELECT *`, a silent semantic change.
fn reject_wildcard_options(opts: &sql::WildcardAdditionalOptions) -> Result<(), Error> {
    if opts.opt_ilike.is_some()
        || opts.opt_exclude.is_some()
        || opts.opt_except.is_some()
        || opts.opt_replace.is_some()
        || opts.opt_rename.is_some()
    {
        return unsupported("wildcard with EXCEPT / EXCLUDE / REPLACE / RENAME / ILIKE");
    }
    Ok(())
}

/// Normalize an identifier with NusaDB semantics: unquoted identifiers fold
/// to lowercase (so `Users` == `users` == `USERS`); quoted identifiers
/// (`"User"`) preserve their case verbatim.
fn fold_ident(ident: &sql::Ident) -> String {
    if ident.quote_style.is_some() {
        ident.value.clone()
    } else {
        ident.value.to_lowercase()
    }
}

/// One component of a (possibly qualified) object name. sqlparser 0.62 models each part as
/// [`sql::ObjectNamePart`] — a plain identifier or a dialect-specific part-yielding function call
/// (dialect-specific); only plain identifiers are in the NusaDB surface, so a function part is
/// rejected loudly rather than folded.
fn part_ident(part: &sql::ObjectNamePart) -> Result<&sql::Ident, Error> {
    part.as_ident()
        .ok_or_else(|| Error::Unsupported(format!("object name part `{part}`")))
}

/// [`fold_ident`] over an [`sql::ObjectNamePart`] (see [`part_ident`]).
fn fold_part(part: &sql::ObjectNamePart) -> Result<String, Error> {
    part_ident(part).map(fold_ident)
}

/// Accept a `COLLATE <name>` clause only when it names the byte-order collation NusaDB already uses
/// (`C` / `POSIX`), as a no-op; otherwise reject it loudly.
///
/// NusaDB sorts text by byte value — deterministic, and all a single-node OLTP target needs — which
/// is exactly the SQL-standard `C` / `POSIX` collation. So `COLLATE "C"` / `"POSIX"` asks for what
/// NusaDB already does and changes nothing, while a locale collation (`"en_US"`, ICU, …) is refused
/// with an honest error rather than silently ignored: silently applying byte order to a query that
/// asked for locale order would be a wrong result with no signal. The final name component is used,
/// so a schema-qualified collation name is tolerated (only its last part is matched).
/// Case-insensitive so `"c"` and `C` are also accepted.
fn require_byte_order_collation(name: &sql::ObjectName) -> Result<(), Error> {
    let ident = name
        .0
        .last()
        .map(part_ident)
        .transpose()?
        .map_or("", |i| i.value.as_str());
    if ident.eq_ignore_ascii_case("C") || ident.eq_ignore_ascii_case("POSIX") {
        Ok(())
    } else {
        unsupported(&format!(
            "COLLATE \"{ident}\" is not supported (NusaDB sorts text by byte value; only the \
             byte-order \"C\" / \"POSIX\" collation is accepted)"
        ))
    }
}

/// Fold a table-alias column list (`AS x(a, b)`). A typed alias column (`AS x(a INT)` — a
/// typed-alias form sqlparser 0.62 newly models) is out of surface, rejected rather than having its
/// type silently dropped.
fn fold_alias_columns(columns: &[sql::TableAliasColumnDef]) -> Result<Vec<String>, Error> {
    columns
        .iter()
        .map(|c| {
            if c.data_type.is_some() {
                return unsupported("table alias column with a declared type");
            }
            Ok(fold_ident(&c.name))
        })
        .collect()
}

/// Fold a column name that sqlparser 0.62 models as a full `ObjectName` (INSERT / MERGE INSERT
/// column lists). A column name is a single identifier — a qualified name there is out of surface.
fn column_ident_name(name: &sql::ObjectName) -> Result<String, Error> {
    match name.0.as_slice() {
        [part] => fold_part(part),
        _ => unsupported("qualified column name in a column list"),
    }
}

/// The 0.51-shaped `(LIMIT, OFFSET, LIMIT BY)` decomposition of a 0.62 `LimitClause`.
type SplitLimit = (Option<sql::Expr>, Option<sql::Offset>, Vec<sql::Expr>);

/// Split the sqlparser 0.62 `LimitClause` envelope into the `(LIMIT, OFFSET, LIMIT BY)` triple the
/// converters were written against. The comma-form `LIMIT <offset>, <limit>` spelling is out of
/// surface.
fn split_limit_clause(clause: Option<sql::LimitClause>) -> Result<SplitLimit, Error> {
    match clause {
        None => Ok((None, None, Vec::new())),
        Some(sql::LimitClause::LimitOffset {
            limit,
            offset,
            limit_by,
        }) => Ok((limit, offset, limit_by)),
        Some(sql::LimitClause::OffsetCommaLimit { .. }) => {
            unsupported("comma-form `LIMIT <offset>, <limit>`")
        },
    }
}

/// Whether an `ORDER BY` clause actually orders anything (an empty expression list does not;
/// `ORDER BY ALL` does — it is rejected downstream by `convert_order_by`).
const fn order_by_is_effective(order_by: &sql::OrderBy) -> bool {
    match &order_by.kind {
        sql::OrderByKind::Expressions(exprs) => !exprs.is_empty(),
        sql::OrderByKind::All(_) => true,
    }
}

/// `PREPARE name [(types)] AS <statement>`. The declared parameter types are dropped (the
/// count comes from the `$n` placeholders); the body is converted but not analyzed here. Only a
/// runnable query (`SELECT`/set-op/`INSERT`/`UPDATE`/`DELETE`) may be prepared.
fn convert_prepare(name: &sql::Ident, statement: sql::Statement) -> Result<ast::Statement, Error> {
    let inner = convert_statement(statement)?;
    if !is_prepareable(&inner) {
        return Err(Error::InvalidStatement(
            "PREPARE accepts only a SELECT, set operation, INSERT, UPDATE, or DELETE".to_owned(),
        ));
    }
    Ok(ast::Statement::Prepare {
        name: fold_ident(name),
        statement: Box::new(inner),
    })
}

/// Whether `stmt` is a statement that `PREPARE` may wrap (a runnable query, not transaction/session
/// control or another PREPARE/EXECUTE).
const fn is_prepareable(stmt: &ast::Statement) -> bool {
    matches!(
        stmt,
        ast::Statement::Select(_)
            | ast::Statement::SetOperation(_)
            | ast::Statement::Insert(_)
            | ast::Statement::Update(_)
            | ast::Statement::Delete(_)
    )
}

/// `EXECUTE name [(args)]`. `USING` is not supported. The argument expressions are kept as
/// expressions here and reduced to constant values by the analyzer.
fn convert_execute(
    name: &sql::ObjectName,
    parameters: Vec<sql::Expr>,
    using: &[sql::ExprWithAlias],
) -> Result<ast::Statement, Error> {
    if !using.is_empty() {
        return Err(Error::Unsupported(
            "EXECUTE ... USING is not supported".to_owned(),
        ));
    }
    // A prepared-statement name is a single identifier (0.62 models it as a full object name).
    let name = match name.0.as_slice() {
        [part] => fold_part(part)?,
        _ => return unsupported("a qualified EXECUTE statement name"),
    };
    let args = parameters
        .into_iter()
        .map(convert_expr)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ast::Statement::Execute { name, args })
}

/// `DEALLOCATE [PREPARE] {name | ALL}`. An unquoted `ALL` is the discard-everything form.
fn convert_deallocate(name: &sql::Ident) -> ast::Statement {
    if name.quote_style.is_none() && name.value.eq_ignore_ascii_case("all") {
        ast::Statement::Deallocate(ast::DeallocateTarget::All)
    } else {
        ast::Statement::Deallocate(ast::DeallocateTarget::Name(fold_ident(name)))
    }
}

// === Statement dispatch ===================================================

// A flat one-arm-per-statement-kind dispatch: its length scales with the
// breadth of the SQL surface, not with branching depth (each arm just
// destructures and delegates). The line cap is the wrong signal here.
/// Fold one `EXPLAIN (...)` utility option into `out`. Supports `FORMAT <text|json>`, `ANALYZE`, and
/// `VERBOSE` (each optionally with a boolean argument). The display/instrumentation toggles
/// (`COSTS`, `BUFFERS`, `SETTINGS`, `WAL`, `TIMING`, `SUMMARY`, `MEMORY`, `GENERIC_PLAN`) are accepted
/// and ignored — the plan format models none of them. Any other option is a loud error rather than
/// silently ignored — matching how the dedicated-field spellings are handled.
fn apply_explain_option(
    opt: &sql::UtilityOption,
    out: &mut ast::ExplainOptions,
) -> Result<(), Error> {
    match opt.name.value.to_ascii_uppercase().as_str() {
        "FORMAT" => {
            let word = explain_option_word(opt).ok_or_else(|| {
                Error::InvalidStatement("EXPLAIN (FORMAT ...) requires a format name".to_owned())
            })?;
            out.format = match word.to_ascii_uppercase().as_str() {
                "TEXT" => ast::ExplainFormat::Text,
                "JSON" => ast::ExplainFormat::Json,
                other => {
                    return Err(Error::InvalidParameterValue(format!(
                        "EXPLAIN (FORMAT {other}) is not supported; only TEXT and JSON"
                    )));
                },
            };
        },
        "ANALYZE" => out.analyze = explain_option_truthy(opt),
        "VERBOSE" => out.verbose = explain_option_truthy(opt),
        // Display/instrumentation toggles the plan format does not model are accepted and ignored:
        // this engine renders its own plan (no cost estimates, buffer counters, or timing), so e.g.
        // `EXPLAIN (COSTS OFF)` is already satisfied by the output shape regardless of the ON/OFF value.
        "COSTS" | "BUFFERS" | "SETTINGS" | "WAL" | "TIMING" | "SUMMARY" | "MEMORY"
        | "GENERIC_PLAN" => {},
        other => {
            return Err(Error::InvalidParameterValue(format!(
                "EXPLAIN option \"{other}\" is not supported"
            )));
        },
    }
    Ok(())
}

/// The identifier / string argument of an `EXPLAIN` utility option — e.g. the `JSON` in `FORMAT JSON`.
fn explain_option_word(opt: &sql::UtilityOption) -> Option<String> {
    match &opt.arg {
        Some(sql::Expr::Identifier(ident)) => Some(fold_ident(ident)),
        Some(sql::Expr::Value(v)) => match &v.value {
            sql::Value::SingleQuotedString(s) | sql::Value::DoubleQuotedString(s) => {
                Some(s.clone())
            },
            _ => None,
        },
        _ => None,
    }
}

/// Whether a boolean-valued `EXPLAIN` option (`ANALYZE` / `VERBOSE`) is on: a bare option is on, an
/// explicit `true`/`on` is on, `false`/`off` is off.
fn explain_option_truthy(opt: &sql::UtilityOption) -> bool {
    match &opt.arg {
        Some(sql::Expr::Value(v)) => matches!(&v.value, sql::Value::Boolean(true)),
        Some(sql::Expr::Identifier(ident)) => matches!(fold_ident(ident).as_str(), "true" | "on"),
        // A bare option (no arg) or any other shape reads as on.
        _ => true,
    }
}

pub(super) fn convert_statement(stmt: sql::Statement) -> Result<ast::Statement, Error> {
    crate::stack::grow_if_short(move || convert_statement_step(stmt))
}

/// [`convert_statement`], with the stack to go on with.
#[allow(
    clippy::too_many_lines,
    reason = "flat per-statement dispatch; grows with the SQL surface, not with complexity"
)]
fn convert_statement_step(stmt: sql::Statement) -> Result<ast::Statement, Error> {
    match stmt {
        sql::Statement::CreateTable(ct) => convert_create_table(ct),
        sql::Statement::CreateIndex(ci) => {
            convert_create_index(ci).map(ast::Statement::CreateIndex)
        },
        sql::Statement::Drop {
            object_type,
            if_exists,
            names,
            cascade,
            purge,
            temporary,
            ..
        } => {
            // PURGE / TEMPORARY request behavior NusaDB does not perform (no recycle bin, no
            // temporary tables), so honor them honestly by rejecting rather than silently running a
            // plain DROP. RESTRICT is the default no-cascade behavior, accepted as-is.
            // CASCADE drops a schema's member tables or, on a table, the FOREIGN KEYs on
            // other tables that reference it; on a table or a view, the materialized views that
            // read it; on a sequence, the column defaults that draw from it. Other object kinds
            // track no dependencies, so CASCADE stays rejected there.
            if cascade
                && !matches!(
                    object_type,
                    sql::ObjectType::Schema
                        | sql::ObjectType::Table
                        | sql::ObjectType::View
                        | sql::ObjectType::Sequence
                )
            {
                return unsupported(
                    "DROP ... CASCADE is not supported for this object kind (NusaDB tracks no \
                     object dependencies; CASCADE applies to DROP SCHEMA, DROP TABLE, DROP VIEW \
                     and DROP SEQUENCE)",
                );
            }
            if purge {
                return unsupported("DROP ... PURGE is not supported");
            }
            if temporary {
                return unsupported(
                    "DROP TEMPORARY is not supported (NusaDB has no temporary objects)",
                );
            }
            convert_drop(object_type, if_exists, cascade, &names)
        },
        sql::Statement::AlterTable(at) => {
            if at.on_cluster.is_some() {
                return unsupported("ALTER TABLE ... ON CLUSTER");
            }
            if at.table_type.is_some() {
                return unsupported("ALTER ICEBERG / DYNAMIC TABLE");
            }
            convert_alter_table(
                &at.name,
                at.if_exists,
                at.only,
                at.operations,
                at.location.is_some(),
            )
            .map(ast::Statement::AlterTable)
        },
        sql::Statement::CreateView(cv) => {
            if cv.or_alter {
                return unsupported("CREATE OR ALTER VIEW");
            }
            if cv.secure {
                return unsupported("CREATE SECURE VIEW");
            }
            if cv.copy_grants {
                return unsupported("CREATE VIEW ... COPY GRANTS");
            }
            if cv.params.is_some() {
                return unsupported("CREATE VIEW with dialect-specific parameters");
            }
            convert_create_view(
                &cv.name,
                cv.or_replace,
                cv.materialized,
                &cv.columns,
                *cv.query,
                cv.if_not_exists,
                cv.temporary,
                cv.with_no_schema_binding,
                &cv.cluster_by,
                cv.comment.as_ref(),
                cv.to.as_ref(),
                &cv.options,
            )
            .map(ast::Statement::CreateView)
        },
        sql::Statement::CreateSchema {
            schema_name,
            if_not_exists,
            with,
            options,
            default_collate_spec,
            clone,
        } => {
            if with.is_some() || options.is_some() {
                return unsupported("CREATE SCHEMA ... WITH / OPTIONS (...)");
            }
            if default_collate_spec.is_some() {
                return unsupported("CREATE SCHEMA ... DEFAULT COLLATE");
            }
            if clone.is_some() {
                return unsupported("CREATE SCHEMA ... CLONE");
            }
            convert_create_schema(schema_name, if_not_exists).map(ast::Statement::CreateSchema)
        },
        sql::Statement::CreateDatabase {
            db_name,
            if_not_exists,
            ..
        } => convert_create_database(&db_name, if_not_exists).map(ast::Statement::CreateDatabase),
        // `CREATE TYPE name AS (field type, ...)` — a composite (row) type. sqlparser's generic
        // grammar parses this form (the `AS ENUM` / `DROP TYPE` forms are recognized earlier by a
        // custom pass), so convert its composite representation here. Any other `CREATE TYPE`
        // representation (RANGE / base SQL definition) is out of surface.
        sql::Statement::CreateType {
            name,
            representation,
        } => convert_create_composite(&name, representation),
        sql::Statement::CreateSequence {
            temporary,
            if_not_exists,
            name,
            data_type,
            sequence_options,
            owned_by,
        } => convert_create_sequence(
            temporary,
            if_not_exists,
            &name,
            data_type.as_ref(),
            sequence_options,
            owned_by.as_ref(),
        )
        .map(ast::Statement::CreateSequence),
        sql::Statement::Truncate(t) => {
            if t.if_exists {
                return unsupported("TRUNCATE ... IF EXISTS");
            }
            if t.on_cluster.is_some() {
                return unsupported("TRUNCATE ... ON CLUSTER");
            }
            // `ONLY` is modelled per target table; `t.table` (the optional `TABLE` keyword) is
            // cosmetic.
            convert_truncate(
                &t.table_names,
                t.partitions.is_some(),
                t.identity.as_ref(),
                t.cascade.as_ref(),
            )
            .map(ast::Statement::Truncate)
        },
        sql::Statement::Insert(insert) => convert_insert(insert).map(ast::Statement::Insert),
        sql::Statement::Query(mut query) => {
            // A WITH prefix on a top-level `INSERT ... SELECT` pushes its CTEs
            // into the source select — the same scoping (the CTEs are visible to the source),
            // so the complete archive-then-remove pattern
            // `WITH m AS (DELETE ... RETURNING) INSERT INTO archive SELECT ... FROM m` runs
            // through the existing modifying-CTE machinery unchanged. UPDATE/DELETE with a
            // WITH prefix (CTE references in WHERE/USING) are a different wiring and stay
            // loudly rejected with a specific message.
            if query.with.is_some() {
                match query.body.as_ref() {
                    sql::SetExpr::Insert(_) => {
                        let with = query.with.take();
                        let sql::SetExpr::Insert(stmt) = *query.body else {
                            return unsupported("internal: INSERT body vanished");
                        };
                        let ast::Statement::Insert(mut insert) = convert_statement(stmt)? else {
                            return unsupported("WITH on a non-INSERT statement body");
                        };
                        let ast::InsertSource::Select(source) = &mut insert.source else {
                            return unsupported(
                                "WITH on INSERT requires a SELECT source (the CTEs are read by the source query)",
                            );
                        };
                        if !source.with.is_empty() {
                            return unsupported(
                                "combining a statement-level WITH and a source-level WITH on one INSERT",
                            );
                        }
                        source.with = query::convert_with(with)?;
                        return Ok(ast::Statement::Insert(insert));
                    },
                    sql::SetExpr::Update(_) | sql::SetExpr::Delete(_) => {
                        return unsupported(
                            "WITH on a top-level UPDATE/DELETE is not yet supported (WITH on INSERT ... SELECT is)",
                        );
                    },
                    _ => {},
                }
            }
            // `SELECT ... INTO t FROM ...` at the top level is the standard's CTAS spelling —
            // desugar to `CREATE TABLE t AS <select>` (same analyzer/executor path). Only the
            // plain form is modelled; TEMPORARY/UNLOGGED stay refused. The `into` field is
            // cleared before conversion so the deep per-SELECT reject (which still guards any
            // non-top position) does not fire.
            if let sql::SetExpr::Select(select) = query.body.as_mut()
                && let Some(into) = select.into.take()
            {
                if into.temporary || into.unlogged {
                    return unsupported("SELECT INTO TEMPORARY / UNLOGGED");
                }
                let (schema, name) = table_ref_name(&into.name)?;
                let ast::Statement::Select(body) = convert_query(*query)? else {
                    return unsupported("SELECT ... INTO over a non-SELECT query");
                };
                return Ok(ast::Statement::CreateTableAs(ast::CreateTableAs {
                    schema,
                    name,
                    query: Box::new(body),
                    if_not_exists: false,
                }));
            }
            convert_query(*query)
        },
        sql::Statement::Update(u) => {
            if !u.optimizer_hints.is_empty() {
                return unsupported("optimizer hints");
            }
            if u.output.is_some() {
                return unsupported("UPDATE ... OUTPUT");
            }
            if u.or.is_some() {
                return unsupported("UPDATE OR ROLLBACK/ABORT/... (conflict clause)");
            }
            if !u.order_by.is_empty() || u.limit.is_some() {
                return unsupported("UPDATE ... ORDER BY / LIMIT");
            }
            convert_update(&u.table, u.assignments, u.from, u.selection, u.returning)
                .map(ast::Statement::Update)
        },
        sql::Statement::Delete(delete) => convert_delete(delete).map(ast::Statement::Delete),
        sql::Statement::Merge(m) => {
            if !m.optimizer_hints.is_empty() {
                return unsupported("optimizer hints");
            }
            if m.output.is_some() {
                return unsupported("MERGE ... OUTPUT");
            }
            convert_merge(m.into, &m.table, m.source, *m.on, m.clauses).map(ast::Statement::Merge)
        },
        sql::Statement::Explain {
            statement,
            analyze,
            verbose,
            format,
            options,
            ..
        } => {
            // FORMAT TEXT (default) and JSON are supported; other formats (e.g. GRAPHVIZ) are
            // rejected rather than silently ignored. (0.62 wraps the format in a keyword-vs-`=`
            // spelling kind — both spellings carry the same format.)
            let format = format.map(|kind| match kind {
                sql::AnalyzeFormatKind::Keyword(f) | sql::AnalyzeFormatKind::Assignment(f) => f,
            });
            let mut opts = ast::ExplainOptions {
                analyze,
                verbose,
                format: match format {
                    None | Some(sql::AnalyzeFormat::TEXT) => ast::ExplainFormat::Text,
                    Some(sql::AnalyzeFormat::JSON) => ast::ExplainFormat::Json,
                    Some(other) => {
                        return Err(Error::InvalidParameterValue(format!(
                            "EXPLAIN (FORMAT {other}) is not supported; only TEXT and JSON"
                        )));
                    },
                },
            };
            // The parenthesized `EXPLAIN (FORMAT JSON, ANALYZE, VERBOSE)` form carries its settings as
            // a utility-option list rather than the dedicated fields; fold each into `opts`.
            for opt in options.into_iter().flatten() {
                apply_explain_option(&opt, &mut opts)?;
            }
            let inner = convert_statement(*statement)?;
            Ok(ast::Statement::Explain(Box::new(inner), opts))
        },
        sql::Statement::Analyze(a) => {
            if a.compute_statistics {
                return unsupported("ANALYZE ... COMPUTE STATISTICS");
            }
            let Some(ref table_name) = a.table_name else {
                // Bare `ANALYZE` (no table) refreshes statistics for every user table, like the
                // `ANALYZE` clause of `VACUUM ANALYZE`. Any other clause needs a table to attach to.
                if a.partitions.is_some() || !a.columns.is_empty() || a.cache_metadata || a.noscan {
                    return unsupported("ANALYZE without a table name takes no further options");
                }
                return Ok(ast::Statement::Analyze(ast::Analyze {
                    schema: None,
                    table: None,
                    columns: Vec::new(),
                }));
            };
            convert_analyze(
                table_name,
                a.partitions.as_deref(),
                a.columns,
                a.cache_metadata,
                a.noscan,
            )
        },
        sql::Statement::Prepare {
            name, statement, ..
        } => convert_prepare(&name, *statement),
        sql::Statement::Execute {
            name,
            parameters,
            has_parentheses: _,
            immediate,
            into,
            using,
            output,
            default,
        } => {
            if immediate {
                return unsupported("EXECUTE IMMEDIATE");
            }
            if !into.is_empty() {
                return unsupported("EXECUTE ... INTO");
            }
            if output {
                return unsupported("EXECUTE ... OUTPUT");
            }
            if default {
                return unsupported("EXECUTE ... DEFAULT");
            }
            let Some(name) = name else {
                return unsupported("EXECUTE without a statement name");
            };
            convert_execute(&name, parameters, &using)
        },
        sql::Statement::Deallocate { name, .. } => Ok(convert_deallocate(&name)),
        sql::Statement::StartTransaction { modes, .. } => {
            convert_transaction_modes(modes).map(ast::Statement::BeginTransaction)
        },
        sql::Statement::Commit { chain, .. } => Ok(ast::Statement::Commit { chain }),
        sql::Statement::Rollback {
            savepoint: None,
            chain,
        } => Ok(ast::Statement::Rollback { chain }),
        sql::Statement::Rollback {
            savepoint: Some(name),
            ..
        } => Ok(ast::Statement::RollbackToSavepoint(fold_ident(&name))),
        sql::Statement::Savepoint { name } => Ok(ast::Statement::Savepoint(fold_ident(&name))),
        sql::Statement::ReleaseSavepoint { name } => {
            Ok(ast::Statement::ReleaseSavepoint(fold_ident(&name)))
        },
        sql::Statement::Set(set) => convert_set_statement(set),
        sql::Statement::ShowVariable { variable } => convert_show_variable(&variable),
        // `SHOW DATABASES` is out of surface (`SHOW` reads only a configuration
        // parameter; the cluster listing lives in the `nusadb_databases` catalog). sqlparser 0.62
        // parses it as a first-class statement — route it to the same session-side
        // unknown-parameter rejection (42704) it got in 0.51 via `ShowVariable(["DATABASES"])`.
        sql::Statement::ShowDatabases { .. } => Ok(ast::Statement::Show("databases".to_owned())),
        // `SHOW TABLES` / `SHOW COLUMNS FROM t` — catalog introspection. The optional
        // EXTENDED/FULL/db/filter decorations are not modeled; reject them rather than ignore.
        sql::Statement::ShowTables {
            terse: false,
            history: false,
            extended: false,
            full: false,
            external: false,
            show_options,
        } if show_options_are_empty(&show_options) => Ok(ast::Statement::ShowTables),
        sql::Statement::ShowTables { .. } => {
            unsupported("SHOW TABLES with EXTENDED/FULL/FROM/LIKE is not supported")
        },
        // `SHOW COLUMNS FROM t` — the table lives in the 0.62 `show_options.show_in` envelope.
        sql::Statement::ShowColumns {
            extended: false,
            full: false,
            show_options,
        } => {
            let table_name = show_columns_table(&show_options)?;
            let (schema, table) = table_ref_name(&table_name)?;
            Ok(ast::Statement::ShowColumns(schema, table))
        },
        // `DESCRIBE t` / `DESC t` / `EXPLAIN t` — aliases that list a table's columns.
        sql::Statement::ExplainTable {
            table_name,
            hive_format: None,
            ..
        } => {
            let (schema, table) = table_ref_name(&table_name)?;
            Ok(ast::Statement::ShowColumns(schema, table))
        },
        sql::Statement::ShowColumns { .. } => {
            unsupported("SHOW COLUMNS with EXTENDED/FULL/LIKE is not supported")
        },
        sql::Statement::ExplainTable { .. } => {
            unsupported("DESCRIBE with a Hive format option is not supported")
        },
        // `CALL name(args)` reached through the generic parser (e.g. inside a procedure body);
        // the top-level form is handled earlier by `recognize_call`.
        sql::Statement::Call(func) => convert_call_statement(func),
        sql::Statement::Declare { stmts } => convert_declare_cursor(stmts),
        sql::Statement::Fetch {
            name,
            direction,
            into,
            ..
        } => convert_fetch(&name, direction, into.as_ref()),
        sql::Statement::Close { cursor } => Ok(convert_close(cursor)),
        // `CREATE EXTENSION ...` is accepted as a no-op (NusaDB has no extension system): tools and
        // ORMs routinely issue it for compatibility, and rejecting it blocks otherwise-portable
        // scripts. `SCHEMA`/`VERSION`/`CASCADE` and `IF NOT EXISTS` are all ignored.
        sql::Statement::CreateExtension(ce) => Ok(ast::Statement::CreateExtension {
            name: ce.name.value,
        }),
        other => unsupported(&statement_kind(&other)),
    }
}

/// The kind of a statement the engine does not run, for its `0A000` message: the leading keywords
/// of the statement as the generic parser renders it (`DISCARD ALL`, `CREATE COLLATION`), at most
/// four of them, stopping at the first word that is not a keyword (a name).
fn statement_kind(stmt: &sql::Statement) -> String {
    let text = stmt.to_string();
    let kind: Vec<&str> = text
        .split_whitespace()
        .take_while(|word| {
            word.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
                && sqlparser::keywords::ALL_KEYWORDS
                    .binary_search(word)
                    .is_ok()
        })
        .take(4)
        .collect();
    if kind.is_empty() {
        "this statement".to_owned()
    } else {
        kind.join(" ")
    }
}

// === Shared helpers =======================================================

/// Convert sqlparser transaction modes into [`ast::TransactionSettings`].
/// A repeated isolation level or access mode is rejected.
fn convert_transaction_modes(
    modes: Vec<sql::TransactionMode>,
) -> Result<ast::TransactionSettings, Error> {
    let mut settings = ast::TransactionSettings::default();
    for mode in modes {
        match mode {
            sql::TransactionMode::IsolationLevel(level) => {
                if settings.isolation.is_some() {
                    return unsupported("repeated ISOLATION LEVEL in transaction characteristics");
                }
                settings.isolation = Some(match level {
                    sql::TransactionIsolationLevel::ReadUncommitted => {
                        ast::IsolationLevel::ReadUncommitted
                    },
                    sql::TransactionIsolationLevel::ReadCommitted => {
                        ast::IsolationLevel::ReadCommitted
                    },
                    sql::TransactionIsolationLevel::RepeatableRead => {
                        ast::IsolationLevel::RepeatableRead
                    },
                    sql::TransactionIsolationLevel::Serializable => {
                        ast::IsolationLevel::Serializable
                    },
                    // A dialect-specific level (0.62): not one of the four standard levels.
                    sql::TransactionIsolationLevel::Snapshot => {
                        return unsupported("ISOLATION LEVEL SNAPSHOT");
                    },
                });
            },
            sql::TransactionMode::AccessMode(mode) => {
                if settings.access_mode.is_some() {
                    return unsupported("repeated READ ONLY/WRITE in transaction characteristics");
                }
                settings.access_mode = Some(match mode {
                    sql::TransactionAccessMode::ReadOnly => ast::AccessMode::ReadOnly,
                    sql::TransactionAccessMode::ReadWrite => ast::AccessMode::ReadWrite,
                });
            },
        }
    }
    Ok(settings)
}

/// Convert `SET name = value` into [`ast::Statement::SetVariable`]. `RESET name` arrives
/// here too — sqlparser models it as a `SetVariable` whose value is the `DEFAULT` keyword.
/// Dispatch a `SET ...` statement (0.62 groups every SET form under one `Set` enum). Only the
/// plain single-assignment (`SET name = value` / `SET name TO value`) and `SET TRANSACTION` forms
/// are in surface — everything else (SET ROLE / TIME ZONE / NAMES / session-param) stays rejected,
/// as it was in 0.51.
fn convert_set_statement(set: sql::Set) -> Result<ast::Statement, Error> {
    match set {
        sql::Set::SetTransaction {
            modes,
            snapshot,
            session,
        } => {
            if snapshot.is_some() {
                return unsupported("SET TRANSACTION SNAPSHOT");
            }
            let settings = convert_transaction_modes(modes)?;
            Ok(if session {
                ast::Statement::SetSessionCharacteristics(settings)
            } else {
                ast::Statement::SetTransaction(settings)
            })
        },
        sql::Set::SingleAssignment {
            scope,
            hivevar,
            variable,
            values,
        } => {
            if hivevar {
                return unsupported("SET HIVEVAR");
            }
            // `SET LOCAL` scopes the assignment to the current transaction; `SET SESSION` is
            // the explicit spelling of the default.
            let local = match scope {
                Some(sql::ContextModifier::Local) => true,
                Some(sql::ContextModifier::Global) => return unsupported("SET GLOBAL"),
                Some(sql::ContextModifier::Session) | None => false,
            };
            convert_set_variable(&variable, &values, local)
        },
        sql::Set::ParenthesizedAssignments { .. } | sql::Set::MultipleAssignments { .. } => {
            unsupported("SET with multiple variables")
        },
        sql::Set::SetTimeZone { local, value } => convert_set_time_zone(local, &value),
        other => unsupported(&format!("SET statement `{other}`")),
    }
}

/// Convert `SET [LOCAL] TIME ZONE <value>` — an alias for `SET [LOCAL] timezone TO <value>`. A
/// `LOCAL` scope makes the assignment transaction-lived; a `LOCAL` or `DEFAULT` *value* resets
/// to the session default; a string passes through verbatim (the executor validates it), a
/// number is the hour count east of UTC, and an `INTERVAL` is converted to that hour count (so
/// its ISO sign survives the trip — a `±HH:MM` *string* means the opposite, POSIX-signed zone).
fn convert_set_time_zone(local: bool, value: &sql::Expr) -> Result<ast::Statement, Error> {
    let set_tz = move |value: Option<String>| {
        ast::Statement::SetVariable(ast::SetVariable {
            name: "timezone".to_owned(),
            value,
            local,
        })
    };
    let rendered = match value {
        // `LOCAL` and `DEFAULT` both reset to the session default (sqlparser hands `LOCAL`
        // through as a bare identifier value rather than via its `local` flag).
        sql::Expr::Identifier(id)
            if id.value.eq_ignore_ascii_case("default")
                || id.value.eq_ignore_ascii_case("local") =>
        {
            return Ok(set_tz(None));
        },
        // `SET TIME ZONE -8` — a negated hour count.
        sql::Expr::UnaryOp {
            op: sql::UnaryOperator::Minus,
            expr,
        } => format!("-{}", set_value_text(expr)?),
        sql::Expr::Interval(iv) => {
            // The interval value is a plain literal here (`INTERVAL '+07:00' HOUR TO MINUTE`).
            // An `HH:MM`-shaped body already names its own units, so the leading field is only
            // appended to a bare number — `convert_interval` would append it unconditionally.
            let sql::Expr::Value(v) = &*iv.value else {
                return unsupported("SET TIME ZONE INTERVAL with a non-literal value");
            };
            let raw = match &v.value {
                sql::Value::SingleQuotedString(s) => s.clone(),
                sql::Value::Number(n, _) => n.clone(),
                other => return unsupported(&format!("SET TIME ZONE INTERVAL `{other}`")),
            };
            let text = match iv.leading_field {
                Some(ref field) if !raw.contains(':') && !raw.trim().contains(' ') => {
                    format!("{raw} {}", expr::interval_field_unit(field))
                },
                _ => raw,
            };
            let parsed = crate::interval::Interval::parse(&text).ok_or(Error::InvalidValue {
                ty: nusadb_core::ColumnType::Interval,
                value: text,
            })?;
            if parsed.months != 0 {
                return unsupported("SET TIME ZONE INTERVAL with a months component");
            }
            let minutes = (i64::from(parsed.days) * 86_400_000_000 + parsed.micros) / 60_000_000;
            #[allow(
                clippy::cast_precision_loss,
                reason = "a zone displacement is a handful of hours; minutes fit f64 exactly"
            )]
            let hours = minutes as f64 / 60.0;
            format!("{hours}")
        },
        other => set_value_text(other)?,
    };
    Ok(set_tz(Some(rendered)))
}

fn convert_set_variable(
    name: &sql::ObjectName,
    value: &[sql::Expr],
    local: bool,
) -> Result<ast::Statement, Error> {
    let name = guc_name(name)?;
    // `search_path` is a list: `SET search_path TO a, public` carries several values — render
    // each and join with commas so the session stores the ordered list. Other GUCs take one value.
    if name == "search_path"
        && !matches!(value, [sql::Expr::Identifier(id)] if id.value.eq_ignore_ascii_case("default"))
    {
        let parts = value
            .iter()
            .map(search_path_entry)
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(ast::Statement::SetVariable(ast::SetVariable {
            name,
            value: Some(parts.join(", ")),
            local,
        }));
    }
    let [value] = value else {
        return unsupported("SET requires exactly one value");
    };
    // `RESET name` parses as `SET name = DEFAULT`; model it as a reset (value = None).
    let rendered = match value {
        sql::Expr::Identifier(id) if id.value.eq_ignore_ascii_case("default") => None,
        other => Some(set_value_text(other)?),
    };
    Ok(ast::Statement::SetVariable(ast::SetVariable {
        name,
        value: rendered,
        local,
    }))
}

/// Render one entry of a `SET search_path` list as `SHOW` reports it: an identifier that is not a
/// plain lowercase name (`"$user"`, `"App"`) in double quotes, which the path's reader takes off
/// again; a literal as its text.
fn search_path_entry(expr: &sql::Expr) -> Result<String, Error> {
    let text = set_value_text(expr)?;
    let plain = text
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !text.starts_with(|c: char| c.is_ascii_digit());
    Ok(match expr {
        sql::Expr::Identifier(_) if !plain && !text.is_empty() && !text.contains('"') => {
            format!("\"{text}\"")
        },
        _ => text,
    })
}

/// Render a `SET` right-hand-side value as text. Only literals and bare identifiers are accepted.
fn set_value_text(expr: &sql::Expr) -> Result<String, Error> {
    if let sql::Expr::Value(v) = expr {
        return match &v.value {
            sql::Value::SingleQuotedString(s)
            | sql::Value::EscapedStringLiteral(s)
            | sql::Value::UnicodeStringLiteral(s) => Ok(s.clone()),
            sql::Value::Number(n, _) => Ok(n.clone()),
            sql::Value::Boolean(b) => Ok(b.to_string()),
            _ => unsupported("SET value must be a literal or identifier"),
        };
    }
    match expr {
        sql::Expr::Identifier(id) => Ok(id.value.clone()),
        // A negative number (`SET extra_float_digits = -2`).
        sql::Expr::UnaryOp {
            op: sql::UnaryOperator::Minus,
            expr: inner,
        } if matches!(inner.as_ref(), sql::Expr::Value(v) if matches!(v.value, sql::Value::Number(..))) => {
            Ok(format!("-{}", set_value_text(inner)?))
        },
        _ => unsupported("SET value must be a literal or identifier"),
    }
}

/// Whether a 0.62 `SHOW ...` options envelope carries nothing (no IN/FROM clause, prefix filter,
/// LIMIT, or LIKE/WHERE filter) — the only `SHOW TABLES` shape in surface.
const fn show_options_are_empty(opts: &sql::ShowStatementOptions) -> bool {
    opts.show_in.is_none()
        && opts.starts_with.is_none()
        && opts.limit.is_none()
        && opts.limit_from.is_none()
        && opts.filter_position.is_none()
}

/// Extract the table name of a `SHOW COLUMNS FROM t` from the 0.62 options envelope. Any other
/// decoration (LIKE/WHERE filter, LIMIT, prefix) is rejected rather than ignored.
fn show_columns_table(opts: &sql::ShowStatementOptions) -> Result<sql::ObjectName, Error> {
    if opts.starts_with.is_some()
        || opts.limit.is_some()
        || opts.limit_from.is_some()
        || opts.filter_position.is_some()
    {
        return unsupported("SHOW COLUMNS with EXTENDED/FULL/LIKE is not supported");
    }
    let Some(show_in) = opts.show_in.as_ref() else {
        return unsupported("SHOW COLUMNS without a table (use SHOW COLUMNS FROM <table>)");
    };
    if show_in.parent_type.is_some() {
        return unsupported("SHOW COLUMNS FROM with a parent-object qualifier");
    }
    show_in.parent_name.clone().ok_or_else(|| {
        Error::InvalidStatement(
            "SHOW COLUMNS without a table (use SHOW COLUMNS FROM <table>)".to_owned(),
        )
    })
}

/// Convert `SHOW name` into [`ast::Statement::Show`].
fn convert_show_variable(variable: &[sql::Ident]) -> Result<ast::Statement, Error> {
    // An application's own parameter arrives as its two parts, so join them back into the name it
    // was set under — `SHOW myapp.tenant` has to read what `SET myapp.tenant` wrote.
    let words: Vec<String> = variable.iter().map(fold_ident).collect();
    match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["transaction", "isolation", "level"] => {
            return Ok(ast::Statement::Show("transaction_isolation".to_owned()));
        },
        ["time", "zone"] => return Ok(ast::Statement::Show("timezone".to_owned())),
        _ => {},
    }
    match variable {
        [name] => Ok(ast::Statement::Show(fold_ident(name))),
        [class, setting] => Ok(ast::Statement::Show(format!(
            "{}.{}",
            fold_ident(class),
            fold_ident(setting)
        ))),
        _ => unsupported("SHOW with a multi-word or empty variable name"),
    }
}

/// Extract the name of a configuration parameter for `SET` / `SHOW`.
///
/// A parameter name is not an object name: a dot in it separates an extension class from a setting
/// (`myapp.tenant`), not a schema from a table, so the two parts are joined back together rather
/// than resolved as a qualifier. Only the one- and two-part forms exist; anything longer is not a
/// parameter name at all.
fn guc_name(name: &sql::ObjectName) -> Result<String, Error> {
    match name.0.as_slice() {
        [part] => fold_part(part),
        [class, setting] => Ok(format!("{}.{}", fold_part(class)?, fold_part(setting)?)),
        _ => unsupported("configuration parameter name with more than two parts"),
    }
}

/// Extract a bare object name.
///
/// A schema-qualified name (`schema.table`) is **rejected** rather than silently collapsed to its
/// last component, which would resolve `app.users` and `users` — or `a.t` and `b.t` — to the
/// same object and answer the wrong question. (Consistent with the 3-part `CompoundIdentifier`
/// rejection in `convert_expr`.)
///
/// This is the narrow helper, for statements whose name this parser does not yet resolve through
/// a schema. Statements that do take a qualifier — `CREATE TABLE`, `DROP VIEW`, and table
/// references generally — use [`table_ref_name`] instead. The split is not a considered boundary:
/// it is where multi-schema support reached before these statements were revisited.
///
/// The exception is the `information_schema` schema: `information_schema.tables` is accepted and
/// joined with a `.`.
fn object_name(name: &sql::ObjectName) -> Result<String, Error> {
    match name.0.as_slice() {
        [part] => fold_part(part),
        [schema_part, name_part] => {
            let schema = fold_part(schema_part)?;
            let ident = fold_part(name_part)?;
            if schema == "information_schema" {
                Ok(format!("information_schema.{ident}"))
            } else if schema == PUBLIC_SCHEMA {
                // `public.<name>` resolves to the bare name: `public` is the default schema, so
                // for a statement that does not carry a schema of its own, `public.t` and `t`
                // denote the same object. Any other qualifier is rejected, never collapsed.
                Ok(ident)
            } else {
                unsupported(
                    "a schema qualifier on this statement (it does not resolve one yet; \
                     name the object without a schema, or qualify it with `public.`)",
                )
            }
        },
        [] => unsupported("empty object name"),
        _ => unsupported(
            "a multi-part object name (only a bare name or a `public.` qualifier is understood \
             here)",
        ),
    }
}

/// Extract a reference to a type or a domain: a bare name as it is (the analyzer resolves it
/// through the session's search path), or `schema.name` for a qualified one, `public.name`
/// included, which names the type of that schema only. `what` names the object for messages.
fn type_ref_name(name: &sql::ObjectName, what: &str) -> Result<String, Error> {
    match name.0.as_slice() {
        // Only the default schema can hold a type whose name holds a dot (made by an earlier
        // release), so a single quoted part with a dot names that schema's type.
        [part] => {
            let folded = fold_part(part)?;
            Ok(if folded.contains('.') {
                format!("{PUBLIC_SCHEMA}.{folded}")
            } else {
                folded
            })
        },
        [schema_part, name_part] => Ok(format!(
            "{}.{}",
            fold_part(schema_part)?,
            fold_part(name_part)?
        )),
        [] => unsupported("empty object name"),
        _ => unsupported(&format!(
            "{what} named with more than two parts (only `name` or `schema.name` is understood)"
        )),
    }
}

/// [`type_ref_name`] for the name of a type or a domain being created: neither part may hold a
/// dot, so the key `schema.name` it is filed under names one object (`42602` otherwise).
fn type_create_name(name: &sql::ObjectName, what: &str) -> Result<String, Error> {
    for part in &name.0 {
        let folded = fold_part(part)?;
        if folded.contains('.') {
            return Err(Error::Coded {
                message: format!(
                    "invalid {what} name \"{folded}\": the name of a type or a domain may not \
                     contain a dot"
                ),
                sqlstate: "42602",
            });
        }
    }
    type_ref_name(name, what)
}

/// Resolve a **table-reference** object name into `(schema, name)`. An unqualified name yields
/// `None` — the analyzer resolves it through the session search path (current schema, then `public`).
/// An explicit qualifier yields `Some(schema)`: `public.<x>` selects the default namespace, any other
/// qualifier selects that schema. The synthetic `information_schema.<x>` catalog keeps its flat
/// encoding (`None` schema, `name = "information_schema.<x>"`) so the catalog special-case downstream
/// is untouched. Names with three or more parts (`db.schema.table`) are rejected.
fn table_ref_name(name: &sql::ObjectName) -> Result<(Option<String>, String), Error> {
    match name.0.as_slice() {
        [part] => Ok((None, fold_part(part)?)),
        [schema_part, name_part] => {
            let schema = fold_part(schema_part)?;
            let ident = fold_part(name_part)?;
            if schema == "information_schema" {
                Ok((None, format!("information_schema.{ident}")))
            } else {
                Ok((Some(schema), ident))
            }
        },
        [] => unsupported("empty object name"),
        _ => unsupported("schema-qualified object name with more than two parts (db.schema.table)"),
    }
}

/// The default schema name. A name with no qualifier resolves through the session search path,
/// which ends here, so a `public.` qualifier and a bare name denote the same object.
const PUBLIC_SCHEMA: &str = "public";

#[cfg(test)]
mod tests;

#[cfg(test)]
mod stored_text_tests {
    use super::{parse, text_qualifiers};

    #[test]
    fn qualifiers_are_read_past_comments_and_literals() {
        let read = |sql: &str| text_qualifiers(sql).unwrap();
        assert_eq!(
            read("BEGIN -- a 12\" pipe\n RETURN (SELECT open FROM qapp.flags); END"),
            ["qapp"]
        );
        assert_eq!(read("SELECT open FROM capp /* x */ .flags"), ["capp"]);
        assert_eq!(
            read("SELECT '12\"' <> '' AND (SELECT open FROM sapp.flags)"),
            ["sapp"]
        );
        // A name before a dot is noted whatever it stands for, a table here too.
        assert_eq!(read("SELECT \"App\".t.x FROM \"App\".t"), ["App", "t"]);
        // A literal names a schema only as a sequence or a regclass.
        assert_eq!(read("SELECT 'lit.x', nextval('seqs.ids')"), ["seqs"]);
        assert_eq!(
            read("SELECT 'r.t'::regclass, currval('\"Q\".s')"),
            ["r", "Q"]
        );
        assert!(read("SELECT 'a.b' -- c.d\n /* e.f */").is_empty());
    }

    #[test]
    fn text_that_does_not_tokenize_has_no_qualifiers() {
        assert_eq!(text_qualifiers("SELECT 'open"), None);
    }

    #[test]
    fn a_new_name_may_not_hold_a_control_character_and_an_old_one_is_still_reached() {
        for sql in [
            "CREATE SCHEMA \"\u{0}app\"",
            "CREATE TABLE \"a\u{7}b\" (i INT)",
            "CREATE TABLE t AS SELECT 1 AS \"a\nb\"",
            "CREATE VIEW v (\"a\tb\") AS SELECT 1",
            "ALTER TABLE t RENAME TO \"a\u{1}b\"",
            "ALTER TABLE t RENAME COLUMN c TO \"a\nb\"",
            "ALTER TABLE t ADD COLUMN \"a\nb\" INT",
            "ALTER SCHEMA app RENAME TO \"\u{0}app\"",
            "SELECT 1; CREATE TABLE \"a\u{7}b\" (i INT)",
            "SELECT 1 AS v INTO \"\u{0}nul\"",
            "SELECT 1 AS v INTO TEMP TABLE \"a\nb\"",
            "SELECT 1 AS v INTO app.\"a\tb\"",
            "WITH c AS (SELECT 1 AS v) SELECT v INTO \"a\u{1}b\" FROM c",
        ] {
            let err = crate::parser::parse_statements(sql).expect_err(sql);
            assert_eq!(err.code(), "42602", "{sql}: {err}");
            if !sql.contains(';') {
                let err = parse(sql).expect_err(sql);
                assert_eq!(err.code(), "42602", "{sql}: {err}");
            }
        }
        for sql in [
            "DROP SCHEMA \"\u{0}app\"",
            "DROP TABLE \"a\u{7}b\"",
            "SELECT 1 AS \"a\nb\"",
            "SELECT \"c\nd\" FROM \"tab\tx\"",
            "INSERT INTO \"tab\tx\" (\"c\nd\") VALUES (1)",
            "UPDATE \"\u{1}s\".t SET \"c\nd\" = 2",
            "ALTER TABLE \"tab\tx\" RENAME TO tabx",
            "ALTER TABLE t RENAME COLUMN \"c\nd\" TO cd",
            "ALTER TABLE \"tab\tx\" ADD COLUMN z INT",
            "CREATE TABLE t (i INT); SELECT * FROM \"tab\tx\"",
            "SELECT \"c\nd\" INTO copied FROM \"tab\tx\"",
            "WITH c AS (SELECT 1 AS v) INSERT INTO \"tab\tx\" SELECT v FROM c",
        ] {
            // A statement list is parsed as a routine body is, which takes fewer statements.
            let parsed = if sql.contains(';') {
                crate::parser::parse_statements(sql).map(drop)
            } else {
                parse(sql).map(drop)
            };
            if let Err(e) = parsed {
                panic!("{sql:?}: {e}");
            }
        }
    }
}
