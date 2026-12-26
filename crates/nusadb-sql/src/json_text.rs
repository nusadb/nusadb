//! `json` values kept as the text they were given.
//!
//! A `json` value ([`ast::Value::JsonText`](crate::ast::Value::JsonText)) is the input text itself,
//! validated as JSON and never rewritten: key order, white space, the spelling of numbers,
//! duplicate keys and escapes all stay as written, which is what an application that hashes, signs
//! or shows the document needs. A `jsonb` value ([`ast::Value::Json`](crate::ast::Value::Json)) is
//! the canonical form [`crate::json`] builds instead.
//!
//! # Stored form
//!
//! A `json` column keeps the row slot it always had, a `u32` length then that many bytes. What the
//! bytes hold tells the two forms apart:
//!
//! - written by this release: [`TEXT_TAG`] and then the text exactly as given;
//! - written by an earlier release: the canonical compact text both types shared then, which can
//!   only start with `{`, `[`, `"`, `-`, a digit, `t`, `f` or `n`.
//!
//! [`TEXT_TAG`] is a control byte, which JSON text never starts with (its white space is only
//! space, tab, line feed and carriage return), so one byte decides. An old value is read as its
//! spaced display form, exactly the text it was shown as before, so it reads as it always did and
//! nothing is rewritten when a database opens. A database whose `json` columns may hold the new
//! form is in a data format earlier releases refuse (see `nusadb_btree::format`).
//!
//! # Comparing
//!
//! `json` values compare, sort, group, hash and form index keys by the canonical form of their
//! value ([`canonical`]), as `jsonb` values do, so `'{"a": 1}'` and `'{ "a":1 }'` are equal; only
//! the text a value keeps and shows differs from `jsonb`.

use std::borrow::Cow;

/// The first byte of a stored `json` value kept as its input text (see the module docs). Not
/// `0x01`, which [`crate::jsonb::TAG`] reserves for the binary `jsonb` form.
pub const TEXT_TAG: u8 = 0x02;

/// What a container on the validator's stack expects next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// The first member of an object, or its closing brace.
    FirstKey,
    /// A member key after a comma.
    Key,
    /// The colon after a key.
    Colon,
    /// A value (the document, an element, or a member's value).
    Value,
    /// The first element of an array, or its closing bracket.
    FirstElement,
    /// A comma or the closing bracket or brace of the container on top of the stack.
    Next,
}

const fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// Whether `text` is one JSON value, white space around it allowed, as the `json` type accepts it.
///
/// The grammar is the standard one: objects, arrays, strings with the standard escapes (a `\u`
/// escape needs four hex digits; surrogates are not paired up and `\u0000` is accepted, since the
/// text is kept rather than decoded), numbers without leading zeros or a leading `+`, and `true`,
/// `false`, `null`. It reads the text once, without building a tree and without recursion, so a
/// deeply nested document costs no stack.
#[must_use]
pub fn validate(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut at = 0usize;
    // The open containers, `true` for an object.
    let mut open: Vec<bool> = Vec::new();
    let mut expect = Expect::Value;
    loop {
        while bytes.get(at).copied().is_some_and(is_space) {
            at += 1;
        }
        let Some(&byte) = bytes.get(at) else {
            return expect == Expect::Next && open.is_empty();
        };
        match expect {
            Expect::Next => {
                let Some(&object) = open.last() else {
                    // Something after the document.
                    return false;
                };
                match (byte, object) {
                    (b',', true) => expect = Expect::Key,
                    (b',', false) => expect = Expect::Value,
                    (b'}', true) | (b']', false) => {
                        open.pop();
                        expect = Expect::Next;
                    },
                    _ => return false,
                }
                at += 1;
            },
            Expect::Colon => {
                if byte != b':' {
                    return false;
                }
                at += 1;
                expect = Expect::Value;
            },
            Expect::FirstKey | Expect::Key => {
                if byte == b'}' && expect == Expect::FirstKey {
                    open.pop();
                    at += 1;
                    expect = Expect::Next;
                } else if byte == b'"' {
                    let Some(end) = string_end(bytes, at) else {
                        return false;
                    };
                    at = end;
                    expect = Expect::Colon;
                } else {
                    return false;
                }
            },
            Expect::FirstElement | Expect::Value => {
                if byte == b']' && expect == Expect::FirstElement {
                    open.pop();
                    at += 1;
                    expect = Expect::Next;
                    continue;
                }
                match byte {
                    b'{' => {
                        open.push(true);
                        at += 1;
                        expect = Expect::FirstKey;
                    },
                    b'[' => {
                        open.push(false);
                        at += 1;
                        expect = Expect::FirstElement;
                    },
                    b'"' => {
                        let Some(end) = string_end(bytes, at) else {
                            return false;
                        };
                        at = end;
                        expect = Expect::Next;
                    },
                    b'-' | b'0'..=b'9' => {
                        let Some(end) = number_end(bytes, at) else {
                            return false;
                        };
                        at = end;
                        expect = Expect::Next;
                    },
                    _ => {
                        let rest = bytes.get(at..).unwrap_or_default();
                        let Some(len) = [&b"true"[..], b"false", b"null"]
                            .iter()
                            .find(|word| rest.starts_with(word))
                            .map(|word| word.len())
                        else {
                            return false;
                        };
                        at += len;
                        expect = Expect::Next;
                    },
                }
            },
        }
    }
}

/// The offset just past the string whose opening quote is at `at`, or `None` if it is not a valid
/// string (unterminated, a raw control character, or a bad escape).
fn string_end(bytes: &[u8], at: usize) -> Option<usize> {
    let mut at = at + 1;
    loop {
        match *bytes.get(at)? {
            b'"' => return Some(at + 1),
            b'\\' => match *bytes.get(at + 1)? {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => at += 2,
                b'u' => {
                    let hex = bytes.get(at + 2..at + 6)?;
                    if !hex.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    at += 6;
                },
                _ => return None,
            },
            0x00..=0x1F => return None,
            _ => at += 1,
        }
    }
}

/// The offset just past the number starting at `at`, or `None` if it is not a valid number.
fn number_end(bytes: &[u8], mut at: usize) -> Option<usize> {
    let digits = |bytes: &[u8], mut at: usize| {
        let start = at;
        while bytes.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        (at > start).then_some(at)
    };
    if bytes.get(at) == Some(&b'-') {
        at += 1;
    }
    match bytes.get(at)? {
        b'0' => at += 1,
        b'1'..=b'9' => at = digits(bytes, at)?,
        _ => return None,
    }
    if bytes.get(at) == Some(&b'.') {
        at = digits(bytes, at + 1)?;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        at = digits(bytes, at)?;
    }
    Some(at)
}

/// The canonical form of the value `text` spells, the one `jsonb` stores.
///
/// It is what a `json` value compares, sorts, groups and indexes by. A text the canonical form
/// cannot hold (nesting deeper than `jsonb` reads, or an escape it refuses) is its own key, so it
/// still compares consistently.
#[must_use]
pub fn canonical(text: &str) -> Cow<'_, str> {
    crate::json::canonicalize(text).map_or(Cow::Borrowed(text), Cow::Owned)
}

/// The text that stands for the value `text` spells.
///
/// That is the display form of its canonical form (what a `jsonb` value shows), or `text` itself
/// when `jsonb` cannot hold it. A composite value writes a `json` field this way, so its canonical
/// text form, which DISTINCT, GROUP BY and index keys use, is the same for every spelling of one
/// document.
#[must_use]
pub fn value_text(text: &str) -> Cow<'_, str> {
    crate::json::canonicalize(text).map_or(Cow::Borrowed(text), |canonical| {
        Cow::Owned(crate::json::display_form(&canonical))
    })
}

/// The text of a stored `json` value (see the module docs).
///
/// That is the text after [`TEXT_TAG`] as is, or the display form of an old canonical value, which
/// is the text it was always read as.
#[must_use]
pub fn from_stored(stored: &str) -> String {
    stored.strip_prefix(char::from(TEXT_TAG)).map_or_else(
        || crate::json::display_form(stored),
        std::borrow::ToOwned::to_owned,
    )
}

/// The `jsonb` canonical text of a stored value of a `json` or `jsonb` column.
///
/// An untagged value is already canonical; a tagged one (left by retyping a `json` column to
/// `jsonb` without rewriting it) is canonicalized, or kept as its text if it cannot be.
#[must_use]
pub fn stored_as_jsonb(stored: &str) -> String {
    stored
        .strip_prefix(char::from(TEXT_TAG))
        .map_or_else(|| stored.to_owned(), |text| canonical(text).into_owned())
}

// ---------------------------------------------------------------------------------------------
// Reading a `json` value: the functions and operators of the `json` type read the text itself,
// in the order it is written, and give the parts of it they return as written.
// ---------------------------------------------------------------------------------------------

/// The text of the member `key` of the object `text`, as written; of a key written twice, the last
/// one. `None` when `text` is not an object or has no such member.
#[must_use]
pub fn member<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let (crate::json::Outer::Object, members) = crate::json::items(text)? else {
        return None;
    };
    members
        .filter(|(name, _)| name.and_then(crate::json::key_text).as_deref() == Some(key))
        .last()
        .map(|(_, value)| value)
}

/// The text of the element at `index` of the array `text` (a negative index counts from the end),
/// as written. `None` when `text` is not an array or the index is out of range.
#[must_use]
pub fn element(text: &str, index: i64) -> Option<&str> {
    let (crate::json::Outer::Array, elements) = crate::json::items(text)? else {
        return None;
    };
    let len = elements.clone().count();
    let at = crate::json::index_among(index, len)?;
    let mut elements = elements;
    elements.nth(at).map(|(_, value)| value)
}

/// The text at the key/index path `steps` of `text`, as written: an object is stepped into by key,
/// an array by an integer step. `None` when a step is missing; an empty path is `text` itself.
#[must_use]
pub fn at_path<'a, S: AsRef<str>>(text: &'a str, steps: &[S]) -> Option<&'a str> {
    let mut here = text.trim_matches(is_space_char);
    for step in steps {
        let step = step.as_ref();
        here = match crate::json::items(here)?.0 {
            crate::json::Outer::Object => member(here, step)?,
            crate::json::Outer::Array => element(here, step.trim().parse::<i64>().ok()?)?,
            crate::json::Outer::Scalar => return None,
        };
    }
    Some(here)
}

const fn is_space_char(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// What `->>` gives for the value written as `raw`: a string's contents, SQL `NULL` (`None`) for a
/// JSON `null`, and any other value as written.
///
/// # Errors
/// `22P02` for a string holding a lone surrogate escape, and `22P05` for one holding `\u0000`:
/// a text value cannot hold either.
pub fn scalar_text(raw: &str) -> Result<Option<String>, crate::error::Error> {
    let raw = raw.trim_matches(is_space_char);
    if raw == "null" {
        return Ok(None);
    }
    if !raw.starts_with('"') {
        return Ok(Some(raw.to_owned()));
    }
    string_contents(raw).map(Some)
}

/// The contents of the JSON string literal `raw` (with its quotes).
fn string_contents(raw: &str) -> Result<String, crate::error::Error> {
    if raw.contains("\\u0000") && unescaped_nul(raw) {
        return Err(crate::error::Error::Coded {
            message: "unsupported Unicode escape sequence: \\u0000 cannot be converted to text"
                .to_owned(),
            sqlstate: "22P05",
        });
    }
    serde_json::from_str::<String>(raw).map_err(|_| crate::error::Error::Coded {
        message: format!(
            "invalid input syntax for type json: a string holds a lone surrogate: {raw}"
        ),
        sqlstate: "22P02",
    })
}

/// Whether the string literal `raw` holds a `\u0000` escape (not an escaped backslash before
/// `u0000`).
fn unescaped_nul(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        if byte == b'\\' {
            if bytes.get(at + 1..at + 6) == Some(b"u0000") {
                return true;
            }
            at += 2;
        } else {
            at += 1;
        }
    }
    false
}

/// The members of the object `text` in the order written, each key's contents and its value as
/// written; a key written twice is listed twice. `None` when `text` is not an object.
#[must_use]
pub fn members(text: &str) -> Option<Vec<(String, &str)>> {
    let (crate::json::Outer::Object, members) = crate::json::items(text)? else {
        return None;
    };
    members
        .map(|(name, value)| Some((name.and_then(crate::json::key_text)?, value)))
        .collect()
}

/// The elements of the array `text` in order, as written. `None` when `text` is not an array.
#[must_use]
pub fn elements(text: &str) -> Option<Vec<&str>> {
    let (crate::json::Outer::Array, elements) = crate::json::items(text)? else {
        return None;
    };
    Some(elements.map(|(_, value)| value).collect())
}

/// What kind of value `text` is, as `json_typeof` names it.
#[must_use]
pub fn kind(text: &str) -> &'static str {
    match text.trim_start_matches(is_space_char).as_bytes().first() {
        Some(b'{') => "object",
        Some(b'[') => "array",
        Some(b'"') => "string",
        Some(b't' | b'f') => "boolean",
        Some(b'n') => "null",
        _ => "number",
    }
}

/// `json_strip_nulls`: `text` without the object members whose value is `null`, at any depth.
///
/// It is written without white space between its parts; every other value keeps its spelling, the
/// members their order, and an array its `null` elements. Read without recursion.
#[must_use]
pub fn strip_nulls(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    // For each open container: whether it is an object, and whether a member or element of it has
    // been written yet.
    let mut open: Vec<(bool, bool)> = Vec::new();
    let mut at = 0usize;
    // A member key read but not yet written: it is written only when its value is not `null`.
    let mut pending_key: Option<&str> = None;
    loop {
        while bytes.get(at).copied().is_some_and(is_space) {
            at += 1;
        }
        let Some(&byte) = bytes.get(at) else {
            break;
        };
        match byte {
            b',' | b':' => {
                at += 1;
                continue;
            },
            b'}' | b']' => {
                open.pop();
                out.push(char::from(byte));
                at += 1;
                continue;
            },
            _ => {},
        }
        // A key: an object expects one where no key is pending.
        if byte == b'"' && open.last().is_some_and(|&(object, _)| object) && pending_key.is_none() {
            let end = string_end(bytes, at).unwrap_or(bytes.len());
            pending_key = text.get(at..end);
            at = end;
            continue;
        }
        // A value: its end, unless it opens a container.
        let end = match byte {
            b'{' | b'[' => at + 1,
            b'"' => string_end(bytes, at).unwrap_or(bytes.len()),
            b'-' | b'0'..=b'9' => number_end(bytes, at).unwrap_or(bytes.len()),
            _ => {
                let rest = bytes.get(at..).unwrap_or_default();
                at + [&b"true"[..], b"false", b"null"]
                    .iter()
                    .find(|word| rest.starts_with(word))
                    .map_or(1, |word| word.len())
            },
        };
        let token = text.get(at..end).unwrap_or_default();
        at = end;
        let key = pending_key.take();
        if key.is_some() && token == "null" {
            continue;
        }
        if let Some((_, written)) = open.last_mut() {
            if *written {
                out.push(',');
            }
            *written = true;
        }
        if let Some(key) = key {
            out.push_str(key);
            out.push(':');
        }
        out.push_str(token);
        match byte {
            b'{' => open.push((true, false)),
            b'[' => open.push((false, false)),
            _ => {},
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_validator_accepts_what_the_json_type_accepts() {
        for ok in [
            "1",
            " -0 ",
            "1e400",
            "1.50",
            "-12.5E+3",
            "0.0e-0",
            "\"\"",
            "\"\\u00e9\\n\\\"\\/\"",
            "\"\\ud800\"",
            "\"\\u0000\"",
            "true",
            "false",
            "null",
            "[]",
            "{}",
            "  {\"b\": 1,  \"a\": 2}  ",
            "{\"k\":1,\"k\":2}",
            "[1, [2, {\"x\": [null]}], \"y\"]",
            "\t\r\n[ ]\n",
            "\"é ✓ 😀\"",
        ] {
            assert!(validate(ok), "{ok:?}");
        }
        let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert!(validate(&deep));
    }

    #[test]
    fn the_validator_refuses_what_is_not_json() {
        for bad in [
            "",
            "   ",
            "x",
            "01",
            "+1",
            ".5",
            "1.",
            "1e",
            "1e+",
            "-",
            "--1",
            "tru",
            "nulll",
            "\"abc",
            "\"a\nb\"",
            "\"\\x\"",
            "\"\\u12\"",
            "\"\\u12g4\"",
            "[1,]",
            "[,1]",
            "{\"a\"}",
            "{\"a\":}",
            "{\"a\":1,}",
            "{ a: 1 }",
            "{\"a\" 1}",
            "[1 2]",
            "[1}",
            "{\"a\":1]",
            "[",
            "]",
            "1 2",
            "{} {}",
            "[1]]",
            "'a'",
            "\u{2}1",
            "\u{a0}1",
        ] {
            assert!(!validate(bad), "{bad:?}");
        }
        let unclosed = "[".repeat(1000);
        assert!(!validate(&unclosed));
    }

    #[test]
    fn a_stored_value_is_read_by_its_tag() {
        let tagged = format!("{}{}", char::from(TEXT_TAG), "{\"b\":1,  \"a\":2}");
        assert_eq!(from_stored(&tagged), "{\"b\":1,  \"a\":2}");
        // An old canonical value reads as the display form it was always shown as.
        assert_eq!(from_stored("{\"a\":2,\"b\":1}"), "{\"a\": 2, \"b\": 1}");
        // A tagged text that is itself canonical-looking is still taken as given.
        let compact = format!("{}{}", char::from(TEXT_TAG), "{\"a\":1}");
        assert_eq!(from_stored(&compact), "{\"a\":1}");
        assert_eq!(stored_as_jsonb(&tagged), "{\"a\":2,\"b\":1}");
        assert_eq!(stored_as_jsonb("{\"a\":2,\"b\":1}"), "{\"a\":2,\"b\":1}");
    }

    #[test]
    fn values_compare_by_their_canonical_form() {
        assert_eq!(canonical("{ \"b\":1, \"a\" : 1e2 }"), "{\"a\":100,\"b\":1}");
        assert_eq!(canonical("{\"k\":1,\"k\":2}"), "{\"k\":2}");
        // Past what the canonical form reads, the text is its own key.
        let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
        assert_eq!(canonical(&deep), deep);
    }

    #[test]
    fn a_member_is_read_as_written_and_the_last_duplicate_wins() {
        let doc = "{\"b\": [1,  2], \"k\": 1, \"k\" : \"last\", \"s\": \"\\u00e9\"}";
        assert_eq!(member(doc, "b"), Some("[1,  2]"));
        assert_eq!(member(doc, "k"), Some("\"last\""));
        assert_eq!(member(doc, "s"), Some("\"\\u00e9\""));
        assert_eq!(member(doc, "zz"), None);
        assert_eq!(member("[1]", "0"), None);
        // A key spelled with an escape is found by its contents.
        assert_eq!(member("{\"\\u0061\": 1}", "a"), Some("1"));
    }

    #[test]
    fn an_element_is_read_as_written_and_counts_from_the_end() {
        let doc = "[10,  \"t\" , [1, 2], 2.50]";
        assert_eq!(element(doc, 0), Some("10"));
        assert_eq!(element(doc, 2), Some("[1, 2]"));
        assert_eq!(element(doc, -1), Some("2.50"));
        assert_eq!(element(doc, -4), Some("10"));
        assert_eq!(element(doc, 4), None);
        assert_eq!(element(doc, -5), None);
        assert_eq!(element("{\"a\": 1}", 0), None);
    }

    #[test]
    fn a_path_steps_by_key_and_index() {
        let doc = " {\"a\": [1, {\"x\" : \"y\"}], \"n\": null} ";
        assert_eq!(at_path(doc, &["a", "1", "x"]), Some("\"y\""));
        assert_eq!(at_path(doc, &["a", "-1"]), Some("{\"x\" : \"y\"}"));
        assert_eq!(at_path(doc, &["n"]), Some("null"));
        assert_eq!(at_path(doc, &["a", "x"]), None);
        assert_eq!(at_path(doc, &["n", "q"]), None);
        let none: [&str; 0] = [];
        assert_eq!(at_path(doc, &none), Some(doc.trim()));
    }

    #[test]
    fn scalar_text_unescapes_strings_only() {
        assert_eq!(
            scalar_text("\"a\\\"b\\u00e9\"").ok().flatten().as_deref(),
            Some("a\"b\u{e9}")
        );
        assert_eq!(scalar_text("1e2").ok().flatten().as_deref(), Some("1e2"));
        assert_eq!(
            scalar_text(" [1,  2] ").ok().flatten().as_deref(),
            Some("[1,  2]")
        );
        assert_eq!(scalar_text("null").ok().flatten(), None);
        // An escaped backslash before `u0000` is not a NUL.
        assert_eq!(
            scalar_text("\"\\\\u0000\"").ok().flatten().as_deref(),
            Some("\\u0000")
        );
        let nul = scalar_text("\"\\u0000\"");
        assert!(matches!(
            nul,
            Err(crate::error::Error::Coded {
                sqlstate: "22P05",
                ..
            })
        ));
        let lone = scalar_text("\"\\ud800\"");
        assert!(matches!(
            lone,
            Err(crate::error::Error::Coded {
                sqlstate: "22P02",
                ..
            })
        ));
    }

    #[test]
    fn members_and_elements_keep_order_and_duplicates() {
        let got = members("{\"b\": 1, \"a\" : [1,2], \"b\": \"x\"}");
        assert_eq!(
            got,
            Some(vec![
                ("b".to_owned(), "1"),
                ("a".to_owned(), "[1,2]"),
                ("b".to_owned(), "\"x\""),
            ])
        );
        assert_eq!(members("[1]"), None);
        assert_eq!(members("{ }"), Some(Vec::new()));
        assert_eq!(
            elements("[1, \"two\" ,null, [3,  4]]"),
            Some(vec!["1", "\"two\"", "null", "[3,  4]"])
        );
        assert_eq!(elements("[ ]"), Some(Vec::new()));
        assert_eq!(elements("3"), None);
    }

    #[test]
    fn kind_names_each_value() {
        for (text, want) in [
            (" {}", "object"),
            ("[]", "array"),
            ("\"s\"", "string"),
            ("true", "boolean"),
            ("false", "boolean"),
            ("null", "null"),
            ("-0", "number"),
            ("1e2", "number"),
        ] {
            assert_eq!(kind(text), want, "{text}");
        }
    }

    #[test]
    fn strip_nulls_drops_null_members_at_any_depth() {
        assert_eq!(
            strip_nulls("{\"a\": null, \"b\" : [1, null],  \"c\": {\"d\":null}, \"e\": 1e2}"),
            "{\"b\":[1,null],\"c\":{},\"e\":1e2}"
        );
        assert_eq!(strip_nulls("[ {\"a\":null}, 1, null ]"), "[{},1,null]");
        assert_eq!(
            strip_nulls("{\"k\":1, \"k\":null, \"k\": 2}"),
            "{\"k\":1,\"k\":2}"
        );
        assert_eq!(strip_nulls(" null "), "null");
        assert_eq!(strip_nulls("{\"a\": \"n,u:l}l\"}"), "{\"a\":\"n,u:l}l\"}");
        // Deep nesting is read without recursion.
        let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert_eq!(strip_nulls(&deep), deep);
    }
}
