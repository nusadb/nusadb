//! Column names that the generic grammar takes for the start of an index clause.
//!
//! In a `CREATE TABLE` element list (and after `ALTER TABLE ... ADD`) the generic grammar reads a
//! leading `KEY`, `INDEX`, `FULLTEXT` or `SPATIAL` as the start of an inline index definition
//! (`KEY name (cols)`), so a column named one of these words failed to parse unless it was quoted:
//! `CREATE TABLE kv (key text PRIMARY KEY, value text)`. None of these words is reserved, and the
//! inline index definition is refused anyway, so such a word is read as a column name whenever
//! what follows it is a column definition: a type name not followed by `(`, a type that takes a
//! modifier list (`key varchar(10)`), or the end of the element (a bare name in a column list).
//! What remains (`KEY idx (a)`, `INDEX (a)`, `KEY USING ...`) is left to the grammar, which keeps
//! refusing it as before.

use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan};

/// The words the generic grammar takes for an inline index clause at the start of a table element.
const INDEX_WORDS: [Keyword; 4] = [
    Keyword::KEY,
    Keyword::INDEX,
    Keyword::FULLTEXT,
    Keyword::SPATIAL,
];

/// Type names that take a parenthesized modifier list (`varchar(10)`, `numeric(10, 2)`). After
/// one of the [`INDEX_WORDS`], such a name followed by `(` is a column's type, never an index name.
const MODIFIED_TYPES: [&str; 17] = [
    "varchar",
    "char",
    "character",
    "nchar",
    "nvarchar",
    "numeric",
    "decimal",
    "dec",
    "bit",
    "varbit",
    "time",
    "timestamp",
    "timestamptz",
    "timetz",
    "float",
    "interval",
    "vector",
];

/// Turn each [`INDEX_WORDS`] keyword that starts a column definition of a `CREATE TABLE` element
/// list or follows the `ADD` of an `ALTER TABLE` into a plain word, so the grammar reads it as the
/// column's name. Only the leading statement is looked at; tokens are changed, never added or
/// removed.
pub(super) fn demote_index_words_in_column_lists(tokens: &mut [TokenWithSpan]) {
    let meaningful: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| !matches!(t.token, Token::Whitespace(_)))
        .map(|(i, _)| i)
        .collect();
    let at = |n: usize| {
        meaningful
            .get(n)
            .and_then(|&i| tokens.get(i))
            .map(|t| &t.token)
    };
    let starts = if is_word(at(0), "create") {
        create_table_element_starts(&at)
    } else if is_word(at(0), "alter") && is_word(at(1), "table") {
        alter_table_add_targets(&at)
    } else {
        return;
    };
    let demoted: Vec<usize> = starts
        .into_iter()
        .filter(|&n| starts_column_definition(&at, n))
        .collect();
    for n in demoted {
        if let Some(&i) = meaningful.get(n)
            && let Some(TokenWithSpan {
                token: Token::Word(word),
                ..
            }) = tokens.get_mut(i)
        {
            word.keyword = Keyword::NoKeyword;
        }
    }
}

/// Whether `token` is the unquoted word `value` (any case).
fn is_word(token: Option<&Token>, value: &str) -> bool {
    matches!(token, Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(value))
}

/// The positions (among the meaningful tokens) where an element of the `CREATE TABLE` element list
/// starts: right after its opening `(` and after each comma at its top level.
fn create_table_element_starts<'t>(at: &impl Fn(usize) -> Option<&'t Token>) -> Vec<usize> {
    let Some(table) = (1..=3).find(|&n| is_word(at(n), "table")) else {
        return Vec::new();
    };
    let mut n = table + 1;
    if is_word(at(n), "if") && is_word(at(n + 1), "not") && is_word(at(n + 2), "exists") {
        n += 3;
    }
    // The table's name: words joined by dots.
    while matches!(at(n), Some(Token::Word(_))) {
        n += 1;
        if matches!(at(n), Some(Token::Period)) {
            n += 1;
        } else {
            break;
        }
    }
    if !matches!(at(n), Some(Token::LParen)) {
        return Vec::new();
    }
    let mut starts = vec![n + 1];
    let mut depth = 0_usize;
    loop {
        match at(n) {
            None => break,
            Some(Token::LParen) => depth += 1,
            Some(Token::RParen) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            },
            Some(Token::Comma) if depth == 1 => starts.push(n + 1),
            Some(_) => {},
        }
        n += 1;
    }
    starts
}

/// The positions (among the meaningful tokens) right after each top-level `ADD` of an
/// `ALTER TABLE`.
fn alter_table_add_targets<'t>(at: &impl Fn(usize) -> Option<&'t Token>) -> Vec<usize> {
    let mut targets = Vec::new();
    let mut depth = 0_usize;
    let mut n = 2;
    loop {
        match at(n) {
            None | Some(Token::SemiColon) => break,
            Some(Token::LParen) => depth += 1,
            Some(Token::RParen) => depth = depth.saturating_sub(1),
            Some(token) if depth == 0 && is_word(Some(token), "add") => targets.push(n + 1),
            Some(_) => {},
        }
        n += 1;
    }
    targets
}

/// Whether the meaningful token at `n` is one of the [`INDEX_WORDS`], unquoted, that starts a
/// column definition rather than an inline index clause.
fn starts_column_definition<'t>(at: &impl Fn(usize) -> Option<&'t Token>, n: usize) -> bool {
    let Some(Token::Word(word)) = at(n) else {
        return false;
    };
    if word.quote_style.is_some() || !INDEX_WORDS.contains(&word.keyword) {
        return false;
    }
    match at(n + 1) {
        // A bare name in a column list (`CREATE TABLE t (id, key) AS ...`): an index clause
        // always has a parenthesized column list.
        Some(Token::Comma | Token::RParen) => true,
        Some(Token::Word(next)) => {
            // `KEY USING btree (a)`, `FULLTEXT KEY (a)`, `FULLTEXT INDEX idx (a)`: index clauses.
            if next.quote_style.is_none()
                && matches!(next.keyword, Keyword::USING | Keyword::KEY | Keyword::INDEX)
            {
                return false;
            }
            // `key text`, `key int NOT NULL`: a type not followed by `(`. A type followed by `(` is
            // a column only for a type that takes modifiers; otherwise `KEY idx (a)` names an index.
            !matches!(at(n + 2), Some(Token::LParen))
                || (next.quote_style.is_none()
                    && MODIFIED_TYPES
                        .iter()
                        .any(|t| next.value.eq_ignore_ascii_case(t)))
        },
        _ => false,
    }
}
