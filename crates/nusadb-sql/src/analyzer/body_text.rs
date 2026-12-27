//! The text values a routine body spells for itself.
//!
//! A sequence is named by text, which a call resolves as it runs. Text the body spells (a
//! literal, or literals put together by operators and built-in functions, such as
//! `'app.' || 'ids'` or `lower('APP.IDS')`) is the routine's own choice: it resolves through the
//! routine's record and is held to what the routine's owner may vouch for. Text a call is handed
//! (an argument, a value read from a table, a column's default) is the caller's, and resolves as
//! the caller's own statement would resolve it. [`BodyText::spells`] tells the two apart by value:
//! text that equals what the body spells is taken as the body's, which errs toward checking it.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::Token;

use crate::ast;
use crate::planner::TypedExprKind;

/// Most closed expressions of one body evaluated for [`BodyText::spells`]: a body with more is
/// read for its literals and the first of them alone.
const MOST_EVALUATED: usize = 4096;

/// The text of a routine body, as the routine is read for a call.
///
/// The values it spells are worked out the first time they are asked for. It is not part of what
/// a record is: two records are equal whatever text they were read with.
#[derive(Clone, Default)]
pub struct BodyText {
    /// The body; `None` for a record read without it, which then spells every value.
    source: Option<Arc<str>>,
    /// What [`spelled_values`] found in `source`.
    spelled: OnceLock<HashSet<String>>,
}

impl BodyText {
    /// The text `source` of a body.
    #[must_use]
    pub fn of(source: &str) -> Self {
        Self {
            source: Some(Arc::from(source)),
            spelled: OnceLock::new(),
        }
    }

    /// Whether the body spells `value` (see the module docs): as a literal, or as the value of an
    /// expression built from literals alone. A body read without its text spells every value.
    #[must_use]
    pub fn spells(&self, value: &str) -> bool {
        let Some(source) = &self.source else {
            return true;
        };
        if source.contains(&format!("'{}'", value.replace('\'', "''"))) {
            return true;
        }
        self.spelled
            .get_or_init(|| spelled_values(source))
            .contains(value)
    }
}

impl PartialEq for BodyText {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for BodyText {}

impl std::fmt::Debug for BodyText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.source.is_some() {
            "BodyText(read)"
        } else {
            "BodyText(none)"
        })
    }
}

/// Every text value `source` spells: each string literal, and the value of each expression built
/// only from literals, operators, casts and built-in functions that always give the same value
/// for the same arguments. Text that does not tokenize spells nothing beyond what
/// [`BodyText::spells`] finds in it directly.
fn spelled_values(source: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let Some(tokens) = crate::parser::significant_tokens(source) else {
        return out;
    };
    let mut evaluated = 0usize;
    let mut skip_to = 0usize;
    for at in 0..tokens.len() {
        let Some(token) = tokens.get(at) else {
            break;
        };
        if let Some(text) = literal_text(token) {
            out.insert(text.to_owned());
        }
        // Inside an expression already evaluated, only what starts a part of it of its own (a
        // parenthesis, a call, or an argument of a call) is worth evaluating again.
        let starts_part = matches!(token, Token::LParen)
            || is_call(&tokens, at)
            || at
                .checked_sub(1)
                .and_then(|before| tokens.get(before))
                .is_some_and(|before| matches!(before, Token::LParen | Token::Comma));
        if at < skip_to && !starts_part {
            continue;
        }
        if evaluated >= MOST_EVALUATED {
            continue;
        }
        let Some(end) = Closed::new(&tokens).expr(at) else {
            continue;
        };
        let Some(span) = tokens.get(at..end) else {
            continue;
        };
        skip_to = skip_to.max(end);
        let lone_literal = span.len() == 1;
        if lone_literal || !span.iter().any(|t| literal_text(t).is_some()) {
            continue;
        }
        evaluated += 1;
        if let Some(value) = evaluate(span) {
            out.insert(value);
        }
    }
    out
}

/// Whether the SQL text `source` calls `nextval`, `currval` or `setval` with a sequence name it does
/// not build from literals alone: a parameter, a column, or an expression over them. Such a name is
/// known only as the call runs, so a SQL function whose body does this runs once per row rather
/// than inlined, where its own body is running and tells its own names from those it was handed.
pub(super) fn names_sequence_by_value(source: &str) -> bool {
    let Some(tokens) = crate::parser::significant_tokens(source) else {
        return false;
    };
    let closed = Closed::new(&tokens);
    (0..tokens.len()).any(|at| {
        is_sequence_call(&tokens, at)
            && !closed
                .expr(at + 2)
                .is_some_and(|end| matches!(tokens.get(end), Some(Token::RParen | Token::Comma)))
    })
}

/// Whether the token at `at` is a call of `nextval`, `currval`, `setval` or `lastval`.
fn is_sequence_call(tokens: &[Token], at: usize) -> bool {
    matches!(tokens.get(at), Some(Token::Word(word))
        if ["nextval", "currval", "setval", "lastval"]
            .iter()
            .any(|f| word.value.eq_ignore_ascii_case(f)))
        && is_call(tokens, at)
}

/// The text of a string literal token.
fn literal_text(token: &Token) -> Option<&str> {
    match token {
        Token::SingleQuotedString(text)
        | Token::EscapedStringLiteral(text)
        | Token::NationalStringLiteral(text) => Some(text),
        Token::DollarQuotedString(quoted) => Some(&quoted.value),
        _ => None,
    }
}

/// Whether the token at `at` names a function called there (a word right before `(`).
fn is_call(tokens: &[Token], at: usize) -> bool {
    matches!(tokens.get(at), Some(Token::Word(_)))
        && matches!(tokens.get(at + 1), Some(Token::LParen))
}

/// The value of the closed expression `span`, when it is text the analysis folds to a constant:
/// built-in functions alone, no sequence call among them (which is never constant, and is not
/// analyzed here at all).
fn evaluate(span: &[Token]) -> Option<String> {
    if (0..span.len()).any(|at| is_sequence_call(span, at)) {
        return None;
    }
    let text = span
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let expr = crate::parser::parse_expression(&text).ok()?;
    let _paused = super::pause_bindings();
    let typed = super::expr::analyze_expr(&expr, &[], &super::EmptyCatalog, None).ok()?;
    match crate::planner::fold_constants(typed).kind {
        TypedExprKind::Literal(ast::Value::Text(value)) => Some(value),
        _ => None,
    }
}

/// A reader of closed expressions over `tokens`: literals, numbers, `TRUE`/`FALSE`/`NULL`,
/// parentheses, unary signs, binary operators, `::` casts, `CAST(.. AS ..)` and calls whose
/// arguments are closed. A word that is not a call (a column, a variable, a parameter) is not.
struct Closed<'t> {
    /// What is read.
    tokens: &'t [Token],
}

impl<'t> Closed<'t> {
    const fn new(tokens: &'t [Token]) -> Self {
        Self { tokens }
    }

    fn at(&self, at: usize) -> Option<&'t Token> {
        self.tokens.get(at)
    }

    /// The end of the closed expression starting at `at`.
    fn expr(&self, at: usize) -> Option<usize> {
        crate::stack::grow_if_short(|| {
            let mut end = self.unary(at)?;
            while matches!(
                self.at(end),
                Some(
                    Token::StringConcat
                        | Token::Plus
                        | Token::Minus
                        | Token::Mul
                        | Token::Div
                        | Token::Mod
                )
            ) {
                end = self.unary(end + 1)?;
            }
            Some(end)
        })
    }

    fn unary(&self, at: usize) -> Option<usize> {
        let at = if matches!(self.at(at), Some(Token::Plus | Token::Minus)) {
            at + 1
        } else {
            at
        };
        let mut end = self.primary(at)?;
        while matches!(self.at(end), Some(Token::DoubleColon)) {
            end = self.type_name(end + 1)?;
        }
        Some(end)
    }

    fn primary(&self, at: usize) -> Option<usize> {
        match self.at(at)? {
            Token::Number(..) => Some(at + 1),
            token if literal_text(token).is_some() => Some(at + 1),
            Token::LParen => {
                let end = self.expr(at + 1)?;
                matches!(self.at(end), Some(Token::RParen)).then_some(end + 1)
            },
            Token::Word(word) if word.quote_style.is_none() => match word.keyword {
                Keyword::TRUE | Keyword::FALSE | Keyword::NULL => Some(at + 1),
                Keyword::CAST => {
                    if !matches!(self.at(at + 1), Some(Token::LParen)) {
                        return None;
                    }
                    let end = self.expr(at + 2)?;
                    if !matches!(self.at(end), Some(Token::Word(w)) if w.keyword == Keyword::AS) {
                        return None;
                    }
                    let end = self.type_name(end + 1)?;
                    matches!(self.at(end), Some(Token::RParen)).then_some(end + 1)
                },
                _ if matches!(self.at(at + 1), Some(Token::LParen)) => self.arguments(at + 2),
                _ => None,
            },
            _ => None,
        }
    }

    /// The end of a call's argument list starting at `at`, right after its `(`.
    fn arguments(&self, at: usize) -> Option<usize> {
        if matches!(self.at(at), Some(Token::RParen)) {
            return Some(at + 1);
        }
        let mut end = self.expr(at)?;
        while matches!(self.at(end), Some(Token::Comma)) {
            end = self.expr(end + 1)?;
        }
        matches!(self.at(end), Some(Token::RParen)).then_some(end + 1)
    }

    /// The end of a type name starting at `at`: a word, with a parenthesized list of numbers.
    fn type_name(&self, at: usize) -> Option<usize> {
        let Some(Token::Word(_)) = self.at(at) else {
            return None;
        };
        let mut end = at + 1;
        if matches!(self.at(end), Some(Token::LParen)) {
            end += 1;
            while matches!(self.at(end), Some(Token::Number(..) | Token::Comma)) {
                end += 1;
            }
            if !matches!(self.at(end), Some(Token::RParen)) {
                return None;
            }
            end += 1;
        }
        Some(end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_spells_its_literals_and_what_it_builds_from_them() {
        let body = BodyText::of(
            "BEGIN DECLARE s text; s := 'ap' || ('p2' || '.late'); \
             RETURN nextval(lower('APP.IDS')) + nextval(replace('a-b', '-', '.')) \
             + nextval('x'::regclass) + nextval(CAST('y' || 'z' AS text)) + nextval(p); END",
        );
        for spelled in ["ap", "app2.late", "app.ids", "a.b", "x", "yz"] {
            assert!(body.spells(spelled), "{spelled}");
        }
        for not_spelled in ["p", "app.late", "app", "a.b.", "zz"] {
            assert!(!body.spells(not_spelled), "{not_spelled}");
        }
    }

    #[test]
    fn an_argument_of_a_call_and_a_cast_part_are_spelled() {
        let body = BodyText::of(
            "SELECT setval('app.' || 'late', 5000) + nextval(('ap' || 'p2.x')::regclass)",
        );
        assert!(body.spells("app.late"));
        assert!(body.spells("app2.x"));
    }

    #[test]
    fn a_sequence_name_known_only_as_the_call_runs_is_found() {
        for by_value in [
            "SELECT nextval(s)",
            "SELECT nextval('app.' || s)",
            "SELECT setval(CASE WHEN x > 0 THEN 'a' ELSE 'b' END, 1)",
            "SELECT currval($1)",
        ] {
            assert!(names_sequence_by_value(by_value), "{by_value}");
        }
        for by_text in [
            "SELECT nextval('app.ids')",
            "SELECT setval('app.' || 'ids', 5) + nextval(lower('X'))",
            "SELECT nextval(('a' || 'b')::regclass) + length(s)",
        ] {
            assert!(!names_sequence_by_value(by_text), "{by_text}");
        }
    }

    #[test]
    fn a_value_built_with_a_name_the_body_does_not_spell_is_not_spelled() {
        let body = BodyText::of("SELECT nextval('app.' || s) + nextval(t.c || 'x')");
        assert!(body.spells("app."));
        assert!(!body.spells("app.ids"));
        assert!(BodyText::default().spells("anything"));
    }
}
