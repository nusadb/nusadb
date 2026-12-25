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
}
