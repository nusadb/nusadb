//! JSON / JSONB value support for the `JSON` column type.
//!
//! A JSON value is stored as its **canonical text** (see [`ast::Value::Json`](crate::ast::Value::Json)):
//! parsed with `serde_json`, then re-serialized by [`to_text`]. Object keys are emitted in the
//! reference engine's `jsonb` order — shorter keys first, then bytewise — and insignificant
//! whitespace is dropped, giving JSONB semantics where `{"b":2,"aa":1}` and `{ "aa": 1, "b": 2 }`
//! normalize to the same text and so compare equal. Operators (`->`, `->>`, `@>`) parse the
//! canonical text on demand.

use serde_json::Value as J;

/// Parse + canonicalize `s`, or `None` if it is not valid JSON.
///
/// Goes through [`parse`], so numbers reach their canonical decimal form rather than being echoed as
/// written, and through [`to_text`], so object keys land in the reference engine's `jsonb` order.
#[must_use]
pub fn canonicalize(s: &str) -> Option<String> {
    Some(to_text(&parse(s)?))
}

/// Parse JSON text into a [`serde_json::Value`].
///
/// Numbers are normalized to canonical decimal on the way in, so `1e3` reads back as `1000` and a
/// long decimal keeps every digit. `serde_json` is built with `arbitrary_precision`, so a number
/// arrives as its source literal rather than a rounded `f64`; without the normalization it would
/// then *print* as that literal (`1e+3`), which is neither the input nor the canonical form.
#[must_use]
pub fn parse(s: &str) -> Option<J> {
    let mut value: J = serde_json::from_str(s).ok()?;
    normalize_numbers(&mut value);
    Some(value)
}

/// Rewrite every number in `value` to its canonical decimal text (see
/// [`crate::jsonb::normalize_number`]). A literal that does not fit is left exactly as written, so
/// the transformation never loses a digit. An integer already in canonical form (see
/// [`is_canonical_integer`]) is its own canonical text and is kept without the decimal round trip,
/// which is what most numbers in a document are.
fn normalize_numbers(value: &mut J) {
    match value {
        J::Number(n) => {
            if is_canonical_integer(n.as_str()) {
                return;
            }
            if let Some(canonical) = crate::jsonb::normalize_number(n.as_str())
                && let Ok(parsed) = serde_json::from_str::<serde_json::Number>(&canonical)
            {
                *n = parsed;
            }
        },
        J::Array(items) => {
            for item in items {
                normalize_numbers(item);
            }
        },
        J::Object(map) => {
            for val in map.values_mut() {
                normalize_numbers(val);
            }
        },
        _ => {},
    }
}

/// Whether the number literal `raw` is an integer already written the way
/// [`crate::jsonb::normalize_number`] writes it: an optional minus, then digits without a leading
/// zero, its value fitting an `i64`. `-0` is not, since it normalizes to `0`.
///
/// The decimal round trip leaves such a literal exactly as it was, so the caller keeps it as written
/// instead.
pub(crate) fn is_canonical_integer(raw: &str) -> bool {
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    match digits.as_bytes() {
        [b'0'] => digits.len() == raw.len(),
        [] | [b'0', ..] => false,
        bytes => {
            bytes.iter().all(u8::is_ascii_digit)
                && (bytes.len() < 19 || (bytes.len() == 19 && raw.parse::<i64>().is_ok()))
        },
    }
}

/// What reading a JSON document into a tree ([`parse`]) takes: see [`tree_size`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TreeSize {
    /// The heap bytes of the tree at most, each block with what the allocator takes beside it.
    pub bytes: usize,
    /// The part of [`bytes`](Self::bytes) in blocks of [`crate::memory::LARGE_BLOCK`] or more,
    /// which the counting allocator counts by itself as they are made.
    pub large: usize,
    /// The elements or members of the outermost array or object (`0` for a scalar).
    pub members: usize,
    /// What the outermost value is.
    pub outer: Outer,
}

/// The outermost value of a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Outer {
    /// A string, number, `true`, `false` or `null`.
    #[default]
    Scalar,
    /// An array.
    Array,
    /// An object.
    Object,
}

impl TreeSize {
    /// The size of `self` and `other` held together.
    #[must_use]
    pub const fn and(self, other: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_add(other.bytes),
            large: self.large.saturating_add(other.large),
            members: self.members.saturating_add(other.members),
            outer: self.outer,
        }
    }

    /// Count a block of `bytes` (as [`block`] gives it).
    const fn add(&mut self, bytes: usize) {
        self.bytes = self.bytes.saturating_add(bytes);
        if bytes >= crate::memory::LARGE_BLOCK {
            self.large = self.large.saturating_add(bytes);
        }
    }

    /// A tree of one block of `bytes`.
    const fn of_block(bytes: usize) -> Self {
        let mut size = Self {
            bytes: 0,
            large: 0,
            members: 0,
            outer: Outer::Scalar,
        };
        size.add(bytes);
        size
    }
}

/// The bytes one element takes in the vector of the array that holds it, or one member's value in
/// the node of the map that holds it.
const SLOT: usize = std::mem::size_of::<J>();

/// What the allocator takes for a block beyond the bytes asked for, and the size it rounds them to.
const BLOCK_ROOM: usize = 16;

/// The bytes a heap block of `bytes` takes (none for an empty string or vector, which allocate
/// nothing).
#[must_use]
pub const fn block(bytes: usize) -> usize {
    if bytes == 0 {
        0
    } else {
        bytes
            .div_ceil(BLOCK_ROOM)
            .saturating_mul(BLOCK_ROOM)
            .saturating_add(BLOCK_ROOM)
    }
}

/// The members one node of an object's map (the standard library's B-tree) holds at most, and at
/// least once the node has been split.
const NODE_MEMBERS: usize = 11;
const NODE_MEMBERS_SPLIT: usize = 5;

/// One node of an object's map: the keys and values of its members, its parent link and counts. A
/// node with children also holds a link to each.
const LEAF_NODE: usize = 16 + NODE_MEMBERS * (std::mem::size_of::<String>() + SLOT);
const INNER_NODE: usize = LEAF_NODE + (NODE_MEMBERS + 1) * std::mem::size_of::<usize>();

/// How deep [`parse`] reads: past this many nested arrays and objects it gives up (the parser's
/// recursion limit), so a deeper document is never read whole.
const PARSE_DEPTH: usize = 127;

/// The longest text a number takes once read: a literal with an exponent is written out in full,
/// which the decimal it is read into keeps to at most a few hundred digits.
const NUMBER_TEXT: usize = 320;

/// Below this length a document is not scanned: its tree is counted at [`TREE_BYTES_PER_BYTE`]
/// times its length, which stays below a large block ([`crate::memory::LARGE_BLOCK`]).
const TREE_SCANNED_FROM: usize = 4 << 10;

/// The most tree bytes one byte of JSON text reads into: an object of one empty key is four bytes
/// (`{"":`) for a whole node.
const TREE_BYTES_PER_BYTE: usize = block(LEAF_NODE).div_ceil(4);

/// The tree bytes of an object of `members` members: one node while they fit it, else the nodes a
/// map of that many members splits into at most.
const fn object_bytes(members: usize) -> usize {
    if members == 0 {
        0
    } else if members <= NODE_MEMBERS {
        block(LEAF_NODE)
    } else {
        let leaves = members.div_ceil(NODE_MEMBERS_SPLIT);
        let inner = leaves.div_ceil(NODE_MEMBERS_SPLIT + 1).saturating_add(1);
        leaves
            .saturating_mul(block(LEAF_NODE))
            .saturating_add(inner.saturating_mul(block(INNER_NODE)))
    }
}

/// The tree bytes of the vector of an array of `elements` elements: it grows by doubling, from
/// four.
fn array_bytes(elements: usize) -> usize {
    if elements == 0 {
        return 0;
    }
    let room = elements
        .checked_next_power_of_two()
        .unwrap_or(usize::MAX)
        .max(4);
    block(room.saturating_mul(SLOT))
}

/// An array or object [`tree_size`] is inside.
struct Open {
    object: bool,
    /// The separators met in it so far.
    commas: usize,
    /// Whether any element or member has started.
    any: bool,
}

impl Open {
    const fn members(&self) -> usize {
        if self.any {
            self.commas.saturating_add(1)
        } else {
            0
        }
    }

    fn bytes(&self) -> usize {
        if self.object {
            object_bytes(self.members())
        } else {
            array_bytes(self.members())
        }
    }
}

/// Where the string whose text starts at `start` ends: at its closing quote, past every escaped
/// character, or past the end of a text that never closes it.
fn string_end(bytes: &[u8], start: usize) -> usize {
    let mut at = start;
    while let Some(&b) = bytes.get(at) {
        match b {
            b'\\' => at += 2,
            b'"' => break,
            _ => at += 1,
        }
    }
    at
}

/// Where the number starting at `at` ends (its last byte), and whether it has an exponent.
fn number_end(bytes: &[u8], mut at: usize) -> (usize, bool) {
    let mut exponent = false;
    while let Some(&b) = bytes.get(at + 1) {
        match b {
            b'0'..=b'9' | b'.' | b'+' | b'-' => at += 1,
            b'e' | b'E' => {
                exponent = true;
                at += 1;
            },
            _ => break,
        }
    }
    (at, exponent)
}

/// What [`parse`] allocates at most to read `text` into a tree, found without reading it.
///
/// It counts the vector of each array, the nodes of each object's map, the bytes of each string, key
/// and number, each block with what the allocator takes beside it. A text shorter than
/// `TREE_SCANNED_FROM` is counted from its length alone, at the most any text of that length can
/// take.
#[must_use]
pub fn tree_size(text: &str) -> TreeSize {
    let bytes = text.as_bytes();
    if bytes.len() < TREE_SCANNED_FROM {
        let outer = match text.trim_start().as_bytes().first() {
            Some(b'[') => Outer::Array,
            Some(b'{') => Outer::Object,
            _ => Outer::Scalar,
        };
        return TreeSize {
            bytes: bytes.len().saturating_mul(TREE_BYTES_PER_BYTE),
            large: 0,
            members: bytes.len().div_ceil(2),
            outer,
        };
    }
    let mut total = TreeSize::default();
    // The vector of the largest array: while it grows to its final room it is held twice for a
    // moment, at half that room and at its whole.
    let mut largest = 0usize;
    let mut open: Vec<Open> = Vec::new();
    let mut at = 0usize;
    while let Some(&byte) = bytes.get(at) {
        // Whatever starts a value marks the array or object it is in as holding one.
        if matches!(
            byte,
            b'"' | b'{' | b'[' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n'
        ) && let Some(inner) = open.last_mut()
        {
            inner.any = true;
        }
        match byte {
            b'"' => {
                let start = at + 1;
                at = string_end(bytes, start);
                total.add(block(at.min(bytes.len()) - start));
            },
            b'{' | b'[' => {
                if open.len() == PARSE_DEPTH {
                    // The parser gives up here: it holds no more than what is counted so far, and
                    // the text it then falls back to.
                    total.add(largest / 2);
                    total.add(block(bytes.len()));
                    return total;
                }
                if open.is_empty() {
                    total.outer = if byte == b'{' {
                        Outer::Object
                    } else {
                        Outer::Array
                    };
                }
                open.push(Open {
                    object: byte == b'{',
                    commas: 0,
                    any: false,
                });
            },
            b'}' | b']' => {
                if let Some(closed) = open.pop() {
                    total.add(closed.bytes());
                    if !closed.object {
                        largest = largest.max(closed.bytes());
                    }
                    if open.is_empty() {
                        total.members = closed.members();
                    }
                }
            },
            b',' => {
                if let Some(inner) = open.last_mut() {
                    inner.commas = inner.commas.saturating_add(1);
                }
            },
            b'-' | b'0'..=b'9' => {
                let start = at;
                let exponent;
                (at, exponent) = number_end(bytes, at);
                let len = at + 1 - start;
                total.add(block(if exponent { len.max(NUMBER_TEXT) } else { len }));
            },
            _ => {},
        }
        at += 1;
    }
    // An array or object never closed (a text that does not parse) is counted as far as it goes.
    for unclosed in &open {
        total.add(unclosed.bytes());
    }
    total.add(largest / 2);
    if let Some(outer) = open.first() {
        total.members = outer.members();
    }
    total
}

/// What [`concat()`] allocates beside the trees of the two documents it joins.
///
/// That is the map of the first object grown by the members of the second (whose nodes are freed as
/// they are taken), or the vector of the joined array.
#[must_use]
pub fn join_size(a: &TreeSize, b: &TreeSize) -> TreeSize {
    let joined = match (a.outer, b.outer) {
        (Outer::Object, Outer::Object) => object_bytes(a.members.saturating_add(b.members)),
        (Outer::Array, Outer::Array) => array_bytes(a.members.saturating_add(b.members)),
        (Outer::Array, _) => array_bytes(a.members.saturating_add(1)),
        (_, Outer::Array) => array_bytes(b.members.saturating_add(1)),
        _ => array_bytes(2),
    };
    TreeSize::of_block(joined)
}

/// The elements of a document's outer array, or the members of its outer object, read one at a time.
///
/// They are read from the text without reading the document into a tree: each is the text of a key
/// (with its quotes, for an object's member) and the text of a value. The text must be a valid
/// document, as a stored JSON value is; a scalar document has no items.
#[derive(Debug, Clone)]
pub struct Items<'a> {
    text: &'a str,
    at: usize,
    object: bool,
    done: bool,
}

/// The outer value of `text` and its [`Items`]; `None` for text that does not start with an array
/// or an object.
#[must_use]
pub fn items(text: &str) -> Option<(Outer, Items<'_>)> {
    let start = text.len() - text.trim_start().len();
    let outer = match text.as_bytes().get(start)? {
        b'[' => Outer::Array,
        b'{' => Outer::Object,
        _ => return None,
    };
    Some((
        outer,
        Items {
            text,
            at: start + 1,
            object: outer == Outer::Object,
            done: false,
        },
    ))
}

impl Items<'_> {
    fn skip_space(&mut self) {
        while self
            .text
            .as_bytes()
            .get(self.at)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.at += 1;
        }
    }

    /// The end of the value starting at `self.at`: the first `,` or closing bracket outside
    /// strings and nested values.
    fn value_end(&self) -> usize {
        let bytes = self.text.as_bytes();
        let mut at = self.at;
        let mut depth = 0usize;
        while let Some(&byte) = bytes.get(at) {
            match byte {
                b'"' => {
                    at = string_end(bytes, at + 1);
                },
                b'[' | b'{' => depth += 1,
                b']' | b'}' | b',' if depth == 0 => return at,
                b']' | b'}' => depth -= 1,
                _ => {},
            }
            at += 1;
        }
        bytes.len()
    }
}

impl<'a> Iterator for Items<'a> {
    type Item = (Option<&'a str>, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        self.skip_space();
        let bytes = self.text.as_bytes();
        if matches!(bytes.get(self.at), None | Some(b']' | b'}')) {
            self.done = true;
            return None;
        }
        let key = if self.object {
            let start = self.at;
            let end = string_end(bytes, start + 1).min(bytes.len());
            let key = self.text.get(start..=end.min(bytes.len() - 1))?;
            self.at = end + 1;
            self.skip_space();
            if bytes.get(self.at) != Some(&b':') {
                self.done = true;
                return None;
            }
            self.at += 1;
            self.skip_space();
            Some(key)
        } else {
            None
        };
        let end = self.value_end();
        let value = self.text.get(self.at..end)?.trim_end();
        self.at = end;
        if bytes.get(self.at) == Some(&b',') {
            self.at += 1;
        } else {
            self.done = true;
        }
        Some((key, value))
    }
}

/// The text of the key literal `literal` (a JSON string with its quotes), or `None` if it is not one.
#[must_use]
pub fn key_text(literal: &str) -> Option<String> {
    serde_json::from_str(literal).ok()
}

/// What `->>` gives for the value `v`: see [`get_field_text`].
#[must_use]
pub fn value_text_of(v: &J) -> Option<String> {
    scalar_text_opt(v)
}

/// Whether `a` contains `b` as `@>` decides it: see [`contains`].
#[must_use]
pub fn value_contains_value(a: &J, b: &J) -> bool {
    value_contains(a, b)
}

/// Whether `key` is present in `v` as `?` decides it: see [`has_key`].
#[must_use]
pub fn key_present_in(v: &J, key: &str) -> bool {
    key_present(v, key)
}

/// Resolve the possibly negative `index` among `len` elements, as `->` does.
#[must_use]
pub fn index_among(index: i64, len: usize) -> Option<usize> {
    resolve_index(index, len)
}

/// Serialize a [`serde_json::Value`] back to canonical (compact) text.
///
/// Object keys are emitted in the reference engine's `jsonb` order — shorter keys first, then
/// bytewise — rather than `serde_json`'s pure-bytewise map order, so a document's canonical form (and
/// therefore its text output, equality and `DISTINCT`) agrees with it. Arrays keep element order and
/// scalars use `serde_json`'s rendering (so number normalization and string escaping are unchanged).
#[must_use]
pub fn to_text(v: &J) -> String {
    let mut out = String::new();
    write_canonical(v, &mut out);
    out
}

/// Append the canonical text of `v` to `out`, as [`to_text`] writes it: a document is built one
/// element at a time this way, each read into a tree only while it is written.
pub fn append_text(v: &J, out: &mut String) {
    write_canonical(v, out);
}

/// Append `s` to `out` as a JSON string, escaped as [`string_literal`] escapes it, without a copy
/// of `s` or of its escaped text.
pub fn append_string(s: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    let mut from = 0;
    for (at, byte) in s.bytes().enumerate() {
        let named = match byte {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0..=0x1f => "",
            _ => continue,
        };
        // Every byte escaped is ASCII, so the text before it ends on a character boundary.
        out.push_str(s.get(from..at).unwrap_or_default());
        if named.is_empty() {
            out.push_str("\\u00");
            for digit in [byte >> 4, byte & 0x0f] {
                out.push(char::from(
                    HEX.get(usize::from(digit)).copied().unwrap_or(b'0'),
                ));
            }
        } else {
            out.push_str(named);
        }
        from = at + 1;
    }
    out.push_str(s.get(from..).unwrap_or_default());
    out.push('"');
}

/// The members of an object built from `pairs`, in the order its canonical text writes them.
///
/// Keys come in `jsonb` order, and of a key given more than once its last value, as a map built from
/// the pairs keeps it.
#[must_use]
pub fn members_in_order<V>(mut pairs: Vec<(String, V)>) -> Vec<(String, V)> {
    // A stable sort keeps the pairs of one key in the order given; the last of them is kept.
    pairs.sort_by(|a, b| crate::jsonb::key_order(&a.0, &b.0));
    let mut out: Vec<(String, V)> = Vec::with_capacity(pairs.len());
    for pair in pairs {
        match out.last_mut() {
            Some(last) if last.0 == pair.0 => *last = pair,
            _ => out.push(pair),
        }
    }
    out
}

/// Recursive worker for [`to_text`]: render `v` compactly with objects in `jsonb` key order.
fn write_canonical(v: &J, out: &mut String) {
    match v {
        J::Object(map) => {
            let mut entries: Vec<(&String, &J)> = map.iter().collect();
            entries.sort_by(|a, b| crate::jsonb::key_order(a.0, b.0));
            out.push('{');
            for (i, (key, val)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                append_string(key, out);
                out.push(':');
                write_canonical(val, out);
            }
            out.push('}');
        },
        J::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        },
        // Scalars are written as `serde_json` renders them, without a string per scalar: a number
        // is its literal (the crate keeps it as text), a string is escaped by [`append_string`],
        // which escapes as `serde_json` does.
        J::Number(n) => out.push_str(n.as_str()),
        J::String(s) => append_string(s, out),
        J::Bool(true) => out.push_str("true"),
        J::Bool(false) => out.push_str("false"),
        J::Null => out.push_str("null"),
    }
}

/// Render `s` as a JSON string literal — quoted, with the necessary escaping. Used when assembling
/// object text by hand (e.g. `row_to_json`), where a field name may contain characters that need
/// escaping.
#[must_use]
pub fn string_literal(s: &str) -> String {
    to_text(&J::String(s.to_owned()))
}

/// Render canonical (compact) JSON text in the spaced *display* form (`{"a": 1, "b": 2}`).
///
/// A space is inserted after each object-member colon and each comma, matching the standard `jsonb`
/// text output. Only the displayed / cast-to-text form is spaced; the stored canonical form (used for
/// storage and comparison) stays compact. Colons and commas inside string literals are untouched.
#[must_use]
pub fn display_form(canonical: &str) -> String {
    let mut out = String::with_capacity(canonical.len() + canonical.len() / 8 + 1);
    let mut in_string = false;
    let mut escaped = false;
    for c in canonical.chars() {
        out.push(c);
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            ':' | ',' if !in_string => out.push(' '),
            _ => {},
        }
    }
    out
}

/// `json -> field` — fetch an object member by name. `None` (SQL `NULL`) if `json` is not an
/// object or the key is absent. Returns the member as canonical JSON text.
#[must_use]
pub fn get_field(json: &str, key: &str) -> Option<String> {
    parse(json)?.get(key).map(to_text)
}

/// `json -> n` — fetch an array element by index (negative counts from the end).
/// `None` if `json` is not an array or the index is out of range.
#[must_use]
pub fn get_index(json: &str, index: i64) -> Option<String> {
    let v = parse(json)?;
    let arr = v.as_array()?;
    let idx = resolve_index(index, arr.len())?;
    arr.get(idx).map(to_text)
}

/// `json ->> field` — like [`get_field`] but returns the member as **text**.
///
/// A JSON string yields its raw contents (unquoted); anything else yields its canonical JSON text;
/// a JSON `null` member yields SQL `NULL`.
#[must_use]
pub fn get_field_text(json: &str, key: &str) -> Option<String> {
    scalar_text_opt(parse(json)?.get(key)?)
}

/// `json ->> n` — like [`get_index`] but returns the element as text (see [`get_field_text`]).
#[must_use]
pub fn get_index_text(json: &str, index: i64) -> Option<String> {
    let v = parse(json)?;
    let arr = v.as_array()?;
    let idx = resolve_index(index, arr.len())?;
    scalar_text_opt(arr.get(idx)?)
}

/// `a @> b` — does the JSON document `a` contain `b`? `None` if either side is invalid JSON.
#[must_use]
pub fn contains(a: &str, b: &str) -> Option<bool> {
    Some(value_contains(&parse(a)?, &parse(b)?))
}

/// `json ? key` (also the `jsonb_exists` function) — whether `key` is a top-level object key, a
/// string element of a top-level array, or equals a scalar string. Invalid JSON → `false`.
#[must_use]
pub fn has_key(json: &str, key: &str) -> bool {
    parse(json).is_some_and(|v| key_present(&v, key))
}

/// `json ?| keys` — whether **any** of `keys` is present per [`has_key`]. An empty list is `false`:
/// none of nothing is present.
#[must_use]
pub fn has_any_key(json: &str, keys: &[&str]) -> bool {
    parse(json).is_some_and(|v| keys.iter().any(|k| key_present(&v, k)))
}

/// `json ?& keys` — whether **every** key in `keys` is present per [`has_key`]. An empty list is
/// `true` (vacuously), matching the reference engine.
#[must_use]
pub fn has_all_keys(json: &str, keys: &[&str]) -> bool {
    parse(json).is_some_and(|v| keys.iter().all(|k| key_present(&v, k)))
}

/// The shared membership test behind `?` / `?|` / `?&`: an object matches by key name, an array by a
/// *string* element (a numeric element never matches the text `'1'`), and a scalar string by
/// equality. Any other document shape has no keys.
fn key_present(v: &J, key: &str) -> bool {
    match v {
        J::Object(map) => map.contains_key(key),
        J::Array(items) => items.iter().any(|e| e.as_str() == Some(key)),
        J::String(s) => s == key,
        _ => false,
    }
}

/// `a || b` — concatenate two JSON documents, as canonical text.
///
/// Two objects merge shallowly, with `b`'s members winning on a shared key (the merge is *not*
/// recursive: `{"a":{"x":1}} || {"a":{"y":2}}` is `{"a":{"y":2}}`). Two arrays concatenate.
/// Otherwise each non-array operand is treated as a one-element array, so `[1,2] || 3` is `[1,2,3]`,
/// `3 || [1,2]` is `[3,1,2]`, and `1 || 2` is `[1,2]`. `None` if either side is invalid JSON.
#[must_use]
pub fn concat(a: &str, b: &str) -> Option<String> {
    let joined = concat_values(parse(a)?, parse(b)?);
    let mut out = String::with_capacity(joined_text_bytes(a, b));
    write_canonical(&joined, &mut out);
    Some(out)
}

/// The room [`concat()`] makes for the text of the document it writes: the canonical texts it joins
/// and the brackets and separator it adds. Two objects that share keys write less.
#[must_use]
pub const fn joined_text_bytes(a: &str, b: &str) -> usize {
    a.len().saturating_add(b.len()).saturating_add(3)
}

fn concat_values(a: J, b: J) -> J {
    match (a, b) {
        (J::Object(mut left), J::Object(right)) => {
            left.extend(right);
            J::Object(left)
        },
        (J::Array(mut left), J::Array(right)) => {
            left.extend(right);
            J::Array(left)
        },
        (J::Array(mut left), other) => {
            left.push(other);
            J::Array(left)
        },
        (other, J::Array(right)) => {
            let mut out = Vec::with_capacity(right.len() + 1);
            out.push(other);
            out.extend(right);
            J::Array(out)
        },
        (left, right) => J::Array(vec![left, right]),
    }
}

/// Why a `json - key` / `json - index` delete does not fit the document's shape.
///
/// Both cases are errors in the reference engine rather than a silently unchanged document, so the
/// caller raises them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteRefusal {
    /// The document is a scalar (a number, string, boolean or `null`): it has nothing to delete.
    Scalar,
    /// An integer index was applied to an object, which is keyed by name and not by position.
    ObjectIndex,
}

/// `json - key` / `json - keys` — remove `keys` from a JSON document, as canonical text.
///
/// From an object, each key removes the member of that name; from an array, each key removes **every**
/// string element equal to it. A key that is not present is not an error. A scalar document is
/// [`DeleteRefusal::Scalar`]. `Ok(None)` means `json` is not valid JSON.
///
/// # Errors
/// [`DeleteRefusal::Scalar`] when the document is not an object or array.
pub fn delete_keys(json: &str, keys: &[&str]) -> Result<Option<String>, DeleteRefusal> {
    let Some(v) = parse(json) else {
        return Ok(None);
    };
    let out = match v {
        J::Object(mut map) => {
            for key in keys {
                map.remove(*key);
            }
            J::Object(map)
        },
        J::Array(mut items) => {
            items.retain(|e| !e.as_str().is_some_and(|s| keys.contains(&s)));
            J::Array(items)
        },
        _ => return Err(DeleteRefusal::Scalar),
    };
    Ok(Some(to_text(&out)))
}

/// `json - n` — remove the array element at index `n`, as canonical text.
///
/// A negative index counts from the end; an index outside the array leaves the document unchanged.
/// `Ok(None)` means `json` is not valid JSON.
///
/// # Errors
/// [`DeleteRefusal::ObjectIndex`] for an object document, [`DeleteRefusal::Scalar`] for a scalar
/// one — an object is keyed by name, and a scalar has nothing to delete.
pub fn delete_index(json: &str, index: i64) -> Result<Option<String>, DeleteRefusal> {
    let Some(v) = parse(json) else {
        return Ok(None);
    };
    let J::Array(mut items) = v else {
        return Err(if matches!(v, J::Object(_)) {
            DeleteRefusal::ObjectIndex
        } else {
            DeleteRefusal::Scalar
        });
    };
    if let Some(idx) = resolve_index(index, items.len()) {
        items.remove(idx);
    }
    Ok(Some(to_text(&J::Array(items))))
}

/// Why a `json #- path` delete could not follow the document. Both are raised by the reference
/// engine rather than silently leaving the document unchanged, so the caller reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeletePathError {
    /// The whole document is a scalar (number / string / boolean / `null`): a non-empty path has
    /// nothing to follow. (A scalar reached *mid-path* is different — navigation stops there and the
    /// document is left unchanged, not an error.)
    ScalarRoot,
    /// A path element addressing an array did not parse as an integer index. Carries the 1-based
    /// position of the element within the path and its text, to reproduce the reference message.
    NonIntegerArrayIndex {
        /// 1-based position of the offending element within the path.
        position: usize,
        /// The offending element text.
        element: String,
    },
}

/// `json #- path` — remove the element at `path` (object keys / array indices given as text), as
/// canonical text.
///
/// Each step follows the document like [`get_path`]: an object step selects a member by key, an
/// array step by the (possibly negative) integer it parses to. The final step then removes an object
/// member of that name, or an array element at that index. A missing object key or an out-of-range
/// array index leaves the document unchanged, as does an empty path. `Ok(None)` means `json` is not
/// valid JSON (the same "not a document" signal the sibling helpers give).
///
/// # Errors
/// [`DeletePathError::ScalarRoot`] when the whole document is a scalar and the path is non-empty, and
/// [`DeletePathError::NonIntegerArrayIndex`] when a step addressing an array is not an integer — both
/// raised by the reference engine.
pub fn delete_path(json: &str, path: &[&str]) -> Result<Option<String>, DeletePathError> {
    let Some(mut root) = parse(json) else {
        return Ok(None);
    };
    if path.is_empty() {
        return Ok(Some(to_text(&root)));
    }
    // A scalar top-level document has nothing to delete from — an error, not a no-op.
    if !matches!(root, J::Object(_) | J::Array(_)) {
        return Err(DeletePathError::ScalarRoot);
    }
    delete_in(&mut root, path, 1)?;
    Ok(Some(to_text(&root)))
}

/// Recursive worker for [`delete_path`]: remove `path` from `node`, where `position` is the 1-based
/// index of `path[0]` within the original path (used only for the not-an-integer error message).
fn delete_in(node: &mut J, path: &[&str], position: usize) -> Result<(), DeletePathError> {
    let Some((seg, rest)) = path.split_first() else {
        return Ok(());
    };
    let last = rest.is_empty();
    match node {
        J::Object(map) => {
            if last {
                map.remove(*seg);
            } else if let Some(child) = map.get_mut(*seg) {
                delete_in(child, rest, position + 1)?;
            }
            // A missing key mid-path leaves the document unchanged.
        },
        J::Array(arr) => {
            // An array step must be an integer, at any depth — the reference engine errors otherwise
            // (before any range check), so a non-integer is reported even when it would be out of range.
            let Ok(index) = seg.parse::<i64>() else {
                return Err(DeletePathError::NonIntegerArrayIndex {
                    position,
                    element: (*seg).to_owned(),
                });
            };
            if let Some(idx) = resolve_index(index, arr.len()) {
                if last {
                    arr.remove(idx);
                } else if let Some(child) = arr.get_mut(idx) {
                    delete_in(child, rest, position + 1)?;
                }
            }
            // An out-of-range index leaves the document unchanged.
        },
        // A scalar reached mid-path: nothing to descend into, so leave it unchanged.
        _ => {},
    }
    Ok(())
}

/// `json #> path` — follow `path` (object keys / array indices given as text) and return the value
/// as canonical JSON text. `None` (SQL `NULL`) if any step is missing or `json` is invalid.
#[must_use]
pub fn get_path(json: &str, path: &[&str]) -> Option<String> {
    navigate(parse(json)?, path).as_ref().map(to_text)
}

/// `json #>> path` — like [`get_path`] but returns the final value as text (see [`get_field_text`]).
/// A JSON `null` at the end of the path yields SQL `NULL`.
#[must_use]
pub fn get_path_text(json: &str, path: &[&str]) -> Option<String> {
    scalar_text_opt(navigate(parse(json)?, path).as_ref()?)
}

/// `json_array_elements(json)` — the elements of a JSON array, each as canonical JSON text.
/// `None` if `json` is not an array (the caller yields no rows in that case).
#[must_use]
pub fn array_elements(json: &str) -> Option<Vec<String>> {
    let v = parse(json)?;
    let arr = v.as_array()?;
    Some(arr.iter().map(to_text).collect())
}

/// `jsonb_array_elements_text(json)` — each element of a JSON array as SQL text.
///
/// A string element yields its raw contents, a JSON `null` yields SQL `NULL` (the inner `None`), and
/// everything else its JSON form. The outer `None` means `json` is not a JSON array.
#[must_use]
pub fn array_elements_text(json: &str) -> Option<Vec<Option<String>>> {
    let v = parse(json)?;
    let arr = v.as_array()?;
    Some(
        arr.iter()
            .map(|e| match e {
                J::Null => None,
                J::String(s) => Some(s.clone()),
                other => Some(to_text(other)),
            })
            .collect(),
    )
}

/// `jsonb_each(json)` — the members of a JSON object as `(key, value)` pairs.
///
/// The value is canonical JSON text, and keys come in the document's canonical (sorted) order, the
/// same order [`object_keys`] gives. `None` if `json` is not a JSON object (including a valid
/// non-object document): the caller reports that rather than yielding no rows.
#[must_use]
pub fn each(json: &str) -> Option<Vec<(String, String)>> {
    match parse(json)? {
        J::Object(map) => {
            let mut pairs: Vec<(String, String)> =
                map.into_iter().map(|(k, v)| (k, to_text(&v))).collect();
            pairs.sort_by(|a, b| crate::jsonb::key_order(&a.0, &b.0));
            Some(pairs)
        },
        _ => None,
    }
}

/// `jsonb_each_text(json)` — like [`each`] but the value is SQL text: a string member yields its raw
/// contents, a JSON `null` yields SQL `NULL` (the inner `None`), everything else its JSON form.
#[must_use]
pub fn each_text(json: &str) -> Option<Vec<(String, Option<String>)>> {
    match parse(json)? {
        J::Object(map) => {
            let mut pairs: Vec<(String, Option<String>)> = map
                .into_iter()
                .map(|(k, v)| {
                    let text = match v {
                        J::Null => None,
                        J::String(s) => Some(s),
                        other => Some(to_text(&other)),
                    };
                    (k, text)
                })
                .collect();
            pairs.sort_by(|a, b| crate::jsonb::key_order(&a.0, &b.0));
            Some(pairs)
        },
        _ => None,
    }
}

/// `json_typeof(json)` — the JSON type name of `json`: `null`/`boolean`/`number`/`string`/`array`/
/// `object`. `None` if `json` is not valid JSON.
#[must_use]
pub fn type_name(json: &str) -> Option<&'static str> {
    Some(match parse(json)? {
        J::Null => "null",
        J::Bool(_) => "boolean",
        J::Number(_) => "number",
        J::String(_) => "string",
        J::Array(_) => "array",
        J::Object(_) => "object",
    })
}

/// `json_array_length(json)` — the element count if `json` is a JSON array, else `None` (SQL `NULL`).
#[must_use]
pub fn array_length(json: &str) -> Option<i64> {
    match parse(json)? {
        J::Array(a) => i64::try_from(a.len()).ok(),
        _ => None,
    }
}

/// `jsonb_strip_nulls(json)` — recursively remove object members whose value is JSON `null`.
///
/// Returns canonical JSON text, or `None` if `json` is invalid. Null elements inside arrays are kept
/// (only object fields are stripped); an object that becomes empty after stripping is retained.
#[must_use]
pub fn strip_nulls(json: &str) -> Option<String> {
    let mut v = parse(json)?;
    strip_nulls_in_place(&mut v);
    Some(to_text(&v))
}

fn strip_nulls_in_place(v: &mut J) {
    match v {
        J::Object(map) => {
            map.retain(|_, val| !val.is_null());
            for val in map.values_mut() {
                strip_nulls_in_place(val);
            }
        },
        J::Array(arr) => {
            for val in arr {
                strip_nulls_in_place(val);
            }
        },
        _ => {},
    }
}

/// `jsonb_pretty(json)` — the JSON re-serialized with indentation for readability, as `TEXT`; `None`
/// if `json` is invalid.
///
/// Matches the reference engine's `jsonb_pretty`: 4-space indentation per level, a space after each
/// object-member colon, object keys in `jsonb` order, and empty containers spread over two lines
/// (`{\n}` / `[\n]`). A top-level scalar is rendered on one line.
#[must_use]
pub fn pretty(json: &str) -> Option<String> {
    let mut out = String::new();
    write_pretty(&parse(json)?, 0, &mut out);
    Some(out)
}

/// Recursive worker for [`pretty`]: render `v` at nesting `level` (4 spaces each).
fn write_pretty(v: &J, level: usize, out: &mut String) {
    let indent = |n: usize, out: &mut String| out.push_str(&"    ".repeat(n));
    match v {
        J::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &J)> = map.iter().collect();
            entries.sort_by(|a, b| crate::jsonb::key_order(a.0, b.0));
            for (i, (key, val)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('\n');
                indent(level + 1, out);
                out.push_str(&string_literal(key));
                out.push_str(": ");
                write_pretty(val, level + 1, out);
            }
            // An empty object still closes on its own line: `{\n}` (with the parent's indent).
            out.push('\n');
            indent(level, out);
            out.push('}');
        },
        J::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('\n');
                indent(level + 1, out);
                write_pretty(item, level + 1, out);
            }
            out.push('\n');
            indent(level, out);
            out.push(']');
        },
        scalar => out.push_str(&to_text(scalar)),
    }
}

/// `jsonb_object_keys(json)` — the top-level field names of a JSON object, in canonical (sorted)
/// order; `None` if `json` is invalid or not an object.
#[must_use]
pub fn object_keys(json: &str) -> Option<Vec<String>> {
    match parse(json)? {
        J::Object(map) => {
            let mut keys: Vec<String> = map.keys().cloned().collect();
            keys.sort_by(|a, b| crate::jsonb::key_order(a, b));
            Some(keys)
        },
        _ => None,
    }
}

/// Convert a runtime [`crate::ast::Value`] to a JSON value (`to_json` / `to_jsonb`).
///
/// Primitives map directly; a `JSON` value embeds as-is; an `ARRAY` maps element-wise; every other
/// type (temporal, UUID, interval, vector) becomes its canonical text string.
#[must_use]
pub fn value_to_json(v: &crate::ast::Value) -> J {
    use crate::ast::Value as V;
    match v {
        V::Null => J::Null,
        V::Bool(b) => J::Bool(*b),
        V::Int(i) => J::Number((*i).into()),
        V::Float(f) => float_to_json(*f),
        V::Text(s) => J::String(s.clone()),
        V::Json(s) | V::JsonText(s) => parse(s).unwrap_or_else(|| J::String(s.clone())),
        V::Numeric(d) => {
            serde_json::from_str(&d.format()).unwrap_or_else(|_| J::String(d.format()))
        },
        // A temporal value uses ISO 8601 in JSON: a `T` between date and time, and `+00:00` (not a
        // bare `+00`) on a zoned timestamp. This is JSON-specific — the general text rendering, used
        // for display and casts, keeps its space separator and `+00` zone.
        V::Timestamp(micros) => {
            J::String(crate::temporal::format_timestamp(*micros).replacen(' ', "T", 1))
        },
        V::TimestampTz(micros) => {
            let iso = crate::temporal::format_timestamp(*micros).replacen(' ', "T", 1);
            J::String(format!("{iso}+00:00"))
        },
        V::Array(items) => J::Array(items.iter().map(value_to_json).collect()),
        other => J::String(crate::display::value_text(other)),
    }
}

/// What the tree [`value_to_json`] makes of `v` takes at most: a document's tree ([`tree_size`]),
/// the text of a string or a number, and the elements of an array.
#[must_use]
pub fn value_tree_size(v: &crate::ast::Value) -> TreeSize {
    use crate::ast::Value as V;
    let one = |bytes: usize| TreeSize::of_block(block(bytes));
    match v {
        V::Null | V::Bool(_) => TreeSize::default(),
        // The digits of a 64-bit integer.
        V::Int(_) => one(20),
        // A float is written without an exponent: short in the usual range, up to a few hundred
        // digits outside it.
        V::Float(f) => {
            if (1e-6..1e15).contains(&f.abs()) || *f == 0.0 {
                one(32)
            } else {
                one(NUMBER_TEXT)
            }
        },
        V::Text(s) => one(s.len()),
        // A document the parser does not read falls back to a string of its text.
        V::Json(s) | V::JsonText(s) => {
            let tree = tree_size(s);
            if tree.bytes >= block(s.len()) {
                tree
            } else {
                one(s.len())
            }
        },
        V::Numeric(d) => one(usize::from(d.scale).max(40).saturating_add(4)),
        V::Array(items) => items.iter().fold(
            TreeSize::of_block(block(items.len().saturating_mul(SLOT))),
            |sum, item| sum.and(value_tree_size(item)),
        ),
        // Every other value is written as a string: a temporal value, a UUID or another scalar is
        // short, a value of a variable length takes a few bytes for each of its own.
        V::Tsvector(s) | V::Tsquery(s) | V::Xml(s) | V::Enum { label: s, .. } => {
            one(s.len().saturating_mul(2).saturating_add(64))
        },
        V::Bytes(b) => one(b.len().saturating_mul(4).saturating_add(64)),
        V::Bit(bits) => one(bits.len().saturating_add(64)),
        V::Vector(items) => one(items.len().saturating_mul(32).saturating_add(64)),
        V::Geometry(
            crate::geometry::GeomVal::Path { points, .. }
            | crate::geometry::GeomVal::Polygon { points },
        ) => one(points.len().saturating_mul(64).saturating_add(64)),
        _ => one(256),
    }
}

/// Convert an `f64` (float8) to its JSON form. A finite value uses the shortest round-trip decimal
/// (so an integral float loses its `.0`, matching the reference: `1.0` renders as `1`); a non-finite
/// one becomes the JSON *string* `"Infinity"` / `"-Infinity"` / `"NaN"`, as the reference does (there
/// is no JSON number for them).
fn float_to_json(f: f64) -> J {
    if f.is_nan() {
        return J::String("NaN".to_owned());
    }
    if f.is_infinite() {
        return J::String(if f < 0.0 { "-Infinity" } else { "Infinity" }.to_owned());
    }
    // `f64`'s `Display` is the shortest round-tripping decimal without an exponent — the same form
    // the reference engine's float-to-json uses — so parsing it as a JSON number is exact.
    serde_json::from_str::<serde_json::Number>(&f.to_string()).map_or(J::Null, J::Number)
}

/// Build a JSON object from `(key, value)` pairs as canonical text (`json_build_object`). A
/// duplicate key keeps the last value, matching the catalog's JSONB semantics.
#[must_use]
pub fn build_object(pairs: Vec<(String, J)>) -> String {
    let map: serde_json::Map<String, J> = pairs.into_iter().collect();
    to_text(&J::Object(map))
}

/// Build a JSON array document from `items` in order (the `json_build_array` constructor).
/// Element order is preserved; an empty input yields `[]`.
#[must_use]
pub fn build_array(items: Vec<J>) -> String {
    to_text(&J::Array(items))
}

/// `jsonb_set(target, path, new_value[, create_missing])`: replace the value at `path`.
///
/// `path` segments are object keys or array indices given as text. Returns the updated document as
/// canonical text, or `None` if `target` is not valid JSON. A missing object key (final or
/// intermediate) is created only when `create_missing`. An array index out of range, or a step into a
/// scalar, leaves the document unchanged.
#[must_use]
pub fn set_path(
    target: &str,
    path: &[String],
    new_value: J,
    create_missing: bool,
) -> Option<String> {
    let mut root = parse(target)?;
    set_in(&mut root, path, new_value, create_missing);
    Some(to_text(&root))
}

/// `jsonb_insert(target, path, new_value [, insert_after])` — insert `new_value` at `path` *without*
/// overwriting.
///
/// At an object the key is added only if absent (an existing key is left untouched); at an array the
/// value is inserted before — or, with `insert_after`, after — the indexed element. Returns canonical
/// JSON, or `None` if `target` is invalid. An out-of-range array index leaves the document unchanged.
#[must_use]
pub fn insert_path(
    target: &str,
    path: &[String],
    new_value: J,
    insert_after: bool,
) -> Option<String> {
    let mut root = parse(target)?;
    insert_in(&mut root, path, new_value, insert_after);
    Some(to_text(&root))
}

/// Recursive worker for [`insert_path`].
fn insert_in(node: &mut J, path: &[String], new_value: J, insert_after: bool) {
    let Some((seg, rest)) = path.split_first() else {
        return;
    };
    let last = rest.is_empty();
    match node {
        J::Object(map) => {
            if last {
                // Add the key only if it is absent — never overwrite (this is the jsonb_set contrast).
                if !map.contains_key(seg) {
                    map.insert(seg.clone(), new_value);
                }
            } else if let Some(child) = map.get_mut(seg) {
                insert_in(child, rest, new_value, insert_after);
            }
        },
        J::Array(arr) => {
            if let Some(idx) = array_index(seg, arr.len()) {
                if last {
                    // `idx < len`, so `idx + 1 <= len` is a valid insertion point (len = push).
                    let at = if insert_after { idx + 1 } else { idx };
                    arr.insert(at, new_value);
                } else if let Some(child) = arr.get_mut(idx) {
                    insert_in(child, rest, new_value, insert_after);
                }
            }
        },
        _ => {},
    }
}

/// Recursive worker for [`set_path`]: mutate `node` at `path`.
fn set_in(node: &mut J, path: &[String], new_value: J, create_missing: bool) {
    let Some((seg, rest)) = path.split_first() else {
        return;
    };
    let last = rest.is_empty();
    match node {
        J::Object(map) => {
            if last {
                if create_missing || map.contains_key(seg) {
                    map.insert(seg.clone(), new_value);
                }
            } else if let Some(child) = map.get_mut(seg) {
                set_in(child, rest, new_value, create_missing);
            } else if create_missing {
                let mut child = J::Object(serde_json::Map::new());
                set_in(&mut child, rest, new_value, create_missing);
                map.insert(seg.clone(), child);
            }
        },
        J::Array(arr) => {
            if let Some(idx) = array_index(seg, arr.len()) {
                if last {
                    if let Some(slot) = arr.get_mut(idx) {
                        *slot = new_value;
                    }
                } else if let Some(child) = arr.get_mut(idx) {
                    set_in(child, rest, new_value, create_missing);
                }
            }
        },
        _ => {},
    }
}

/// Resolve a possibly-negative array-index path segment against a known length, or `None` if it is
/// not a numeric index in range.
fn array_index(seg: &str, len: usize) -> Option<usize> {
    let i: i64 = seg.trim().parse().ok()?;
    let resolved = if i < 0 {
        i64::try_from(len).ok()? + i
    } else {
        i
    };
    usize::try_from(resolved).ok().filter(|&u| u < len)
}

/// One step of the supported `jsonpath` subset.
enum PathStep {
    /// `.key` or `['key']`/`["key"]` — an object member.
    Key(String),
    /// `[n]` — an array element by (possibly negative) index.
    Index(i64),
    /// `[*]` (array elements) or `.*` (object values) — every child (the set-returning step).
    Wildcard,
    /// `.**` — recursive descent: the value itself and every descendant, in document (pre-order).
    RecursiveDescent,
    /// `.type()` / `.size()` — an item method mapping each current value to a derived value.
    Method(ItemMethod),
    /// `? (predicate)` — keep only the current values for which `predicate` holds.
    Filter(Box<FilterExpr>),
}

/// A jsonpath item method (the `.name()` forms). Only the total methods are modelled here — those
/// that always produce a value, so they fit the fallible-free path walker.
#[derive(Clone, Copy)]
enum ItemMethod {
    /// `.type()` — the value's type as a string (`"object"`, `"array"`, `"number"`, …).
    Type,
    /// `.size()` — an array's element count; `1` for any non-array value.
    Size,
}

/// Resolve an item-method name to its variant, or `None` for an unknown method.
fn item_method(name: &str) -> Option<ItemMethod> {
    match name {
        "type" => Some(ItemMethod::Type),
        "size" => Some(ItemMethod::Size),
        _ => None,
    }
}

/// A comparison operator inside a `jsonpath` filter predicate.
#[derive(Clone, Copy)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// The root a filter accessor path starts from: `@` (the item under test) or `$` (the document).
#[derive(Clone, Copy)]
enum FilterRoot {
    Current,
    Root,
}

/// One side of a filter comparison: either an accessor path (relative to `@` or `$`) or a literal.
enum FilterOperand {
    Path {
        root: FilterRoot,
        steps: Vec<PathStep>,
    },
    Literal(J),
}

/// A `jsonpath` filter predicate — the expression inside `? (...)`, and (later) the whole argument to
/// a predicate-check (`@@`). Evaluated with three-valued logic (true / false / unknown); a `?` filter
/// keeps an item only when the predicate is definitely true.
enum FilterExpr {
    /// `a || b || ...`: at least two operands. A chain is one node however long it is written, so
    /// the tree is only as deep as the predicate is nested, which the parser bounds by
    /// [`MAX_FILTER_DEPTH`]; every walk over it recurses that far at most.
    Or(Vec<Self>),
    /// `a && b && ...`: at least two operands, as for [`Self::Or`].
    And(Vec<Self>),
    Not(Box<Self>),
    /// `exists(path)` — true iff the path yields at least one value.
    Exists {
        root: FilterRoot,
        steps: Vec<PathStep>,
    },
    Cmp {
        left: FilterOperand,
        op: CmpOp,
        right: FilterOperand,
    },
    /// `operand starts with operand` — true iff the left string begins with the right string.
    StartsWith {
        operand: FilterOperand,
        prefix: FilterOperand,
    },
    /// `operand like_regex "pattern" [flag "flags"]` — true iff the left string matches the regex.
    /// The pattern is compiled while parsing, so an invalid pattern is an unusable path.
    LikeRegex {
        operand: FilterOperand,
        regex: regex::Regex,
    },
}

/// Compile a `like_regex` pattern with its optional flag string into a matcher, or `None` if the
/// pattern is invalid or a flag is unsupported (either is an unusable path, loud rather than silent).
/// Supported flags: `i` (case-insensitive), `s` (dot matches newline), `m` (per-line `^`/`$`), `q`
/// (treat the pattern as a literal). The default flavor (no flags) already matches the reference
/// engine (`.` does not match a newline; `^`/`$` anchor only at the string ends), so an empty flag
/// string needs no changes.
fn compile_like_regex(pattern: &str, flags: &str) -> Option<regex::Regex> {
    let mut case_insensitive = false;
    let mut dot_matches_new_line = false;
    let mut multi_line = false;
    let mut literal = false;
    for flag in flags.chars() {
        match flag {
            'i' => case_insensitive = true,
            's' => dot_matches_new_line = true,
            'm' => multi_line = true,
            'q' => literal = true,
            _ => return None,
        }
    }
    let pattern = if literal {
        regex::escape(pattern)
    } else {
        pattern.to_owned()
    };
    regex::RegexBuilder::new(&pattern)
        .case_insensitive(case_insensitive)
        .dot_matches_new_line(dot_matches_new_line)
        .multi_line(multi_line)
        .build()
        .ok()
}

/// Consume a `? (...)` filter body from `chars` (the `?` already consumed) and parse it: skip
/// whitespace, require the opening `(`, capture up to the matching `)` (tracking nesting and skipping
/// parentheses inside string literals), then parse the captured text as a predicate. An unusable
/// path if the parentheses are unbalanced or the body is not a valid predicate.
fn capture_filter(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<FilterExpr, PathQueryError> {
    while matches!(chars.peek(), Some(' ' | '\t' | '\n' | '\r')) {
        chars.next();
    }
    if chars.next() != Some('(') {
        return Err(PathQueryError::UnusablePath);
    }
    let mut inner = String::new();
    let mut depth = 1u32;
    let mut quote: Option<char> = None;
    for ch in chars.by_ref() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else {
            match ch {
                '"' | '\'' => quote = Some(ch),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                },
                _ => {},
            }
        }
        inner.push(ch);
    }
    if depth != 0 {
        return Err(PathQueryError::UnusablePath);
    }
    parse_filter(&inner)
}

/// Parse the supported `jsonpath` subset: `$` root, `.key`, `.*`, `.**` (recursive descent),
/// `.type()`/`.size()` item methods, `['key']`/`["key"]`, `[n]`, `[*]`, and `? (predicate)` filters.
/// An unusable path for any syntax outside the subset (e.g. the level-bounded `.**{n}` form); too
/// deep for a filter nested past [`MAX_FILTER_DEPTH`].
fn parse_jsonpath(path: &str) -> Result<Vec<PathStep>, PathQueryError> {
    let unusable = PathQueryError::UnusablePath;
    let mut chars = path.trim().chars().peekable();
    if chars.next().ok_or(unusable)? != '$' {
        return Err(unusable);
    }
    let mut steps = Vec::new();
    while let Some(&c) = chars.peek() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                chars.next();
            },
            '?' => {
                chars.next();
                steps.push(PathStep::Filter(Box::new(capture_filter(&mut chars)?)));
            },
            '.' => {
                chars.next();
                if chars.peek() == Some(&'*') {
                    chars.next();
                    // `.**` is recursive descent; `.*` is a single-level wildcard.
                    if chars.peek() == Some(&'*') {
                        chars.next();
                        // The level-bounded form `.**{n}` is not supported (reject it loudly rather
                        // than treat the `{...}` as a key).
                        if chars.peek() == Some(&'{') {
                            return Err(unusable);
                        }
                        steps.push(PathStep::RecursiveDescent);
                    } else {
                        steps.push(PathStep::Wildcard);
                    }
                    continue;
                }
                let mut key = String::new();
                while let Some(&c) = chars.peek() {
                    if c == '.' || c == '[' || c == '(' {
                        break;
                    }
                    key.push(c);
                    chars.next();
                }
                if key.is_empty() {
                    return Err(unusable);
                }
                // A trailing `()` makes this an item method (`.type()`, `.size()`); otherwise a key.
                if chars.peek() == Some(&'(') {
                    chars.next();
                    if chars.next() != Some(')') {
                        return Err(unusable);
                    }
                    steps.push(PathStep::Method(item_method(&key).ok_or(unusable)?));
                } else {
                    steps.push(PathStep::Key(key));
                }
            },
            '[' => {
                chars.next();
                let mut inner = String::new();
                while let Some(&c) = chars.peek() {
                    if c == ']' {
                        break;
                    }
                    inner.push(c);
                    chars.next();
                }
                if chars.next() != Some(']') {
                    return Err(unusable);
                }
                let inner = inner.trim();
                if inner == "*" {
                    steps.push(PathStep::Wildcard);
                } else if let Ok(n) = inner.parse::<i64>() {
                    steps.push(PathStep::Index(n));
                } else if (inner.starts_with('\'') && inner.ends_with('\'') && inner.len() >= 2)
                    || (inner.starts_with('"') && inner.ends_with('"') && inner.len() >= 2)
                {
                    steps.push(PathStep::Key(inner[1..inner.len() - 1].to_owned()));
                } else {
                    return Err(unusable);
                }
            },
            _ => return Err(unusable),
        }
    }
    Ok(steps)
}

/// Recursive-descent parser for the filter predicate inside `? (...)`.
///
/// Grammar (loosest to tightest binding): `||`, then `&&`, then a leading `!`, then a primary — a
/// parenthesized group, an `exists(path)`, or a comparison `operand <cmp> operand`. An operand is an
/// accessor path (rooted at `@` or `$`) or a literal (number / double- or single-quoted string /
/// `true` / `false` / `null`). Returns `None` for anything outside this grammar.
///
/// A `||` or `&&` chain is one node, so only the predicate's nesting (`!`s and parenthesized
/// groups) deepens the tree and the parse; both are bounded by [`MAX_FILTER_DEPTH`], past which the
/// parse stops and `too_deep` is set, so the whole predicate is refused rather than walked.
struct FilterParser {
    chars: Vec<char>,
    pos: usize,
    /// The `!`s and parenthesized groups open at this point.
    depth: usize,
    /// Whether the predicate nests past [`MAX_FILTER_DEPTH`].
    too_deep: bool,
    /// Whether the stack check refused to go deeper: the statement runs on less stack than the
    /// bound needs.
    out_of_stack: bool,
}

/// How deeply a `jsonpath` filter predicate may nest: the `!`s and parenthesized groups on the way
/// from the whole predicate to a comparison. A deeper one is refused with `54001` rather than walked.
const MAX_FILTER_DEPTH: usize = 2000;

impl FilterParser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    /// Enter a `!` or a parenthesized group; `None` (and `too_deep`) past [`MAX_FILTER_DEPTH`], or
    /// (and `out_of_stack`) when the stack check refuses.
    fn enter(&mut self) -> Option<()> {
        if self.depth >= MAX_FILTER_DEPTH {
            self.too_deep = true;
            return None;
        }
        if crate::stack::check().is_err() {
            self.out_of_stack = true;
            return None;
        }
        self.depth += 1;
        Some(())
    }

    const fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
    }

    /// Consume the literal token `tok` if it appears next (after whitespace); else leave `pos` put.
    fn eat(&mut self, tok: &str) -> bool {
        self.skip_ws();
        let toks: Vec<char> = tok.chars().collect();
        if self
            .chars
            .get(self.pos..)
            .is_some_and(|rest| rest.starts_with(&toks))
        {
            self.pos += toks.len();
            true
        } else {
            false
        }
    }

    fn parse_or(&mut self) -> Option<FilterExpr> {
        let first = self.parse_and()?;
        if !self.eat("||") {
            return Some(first);
        }
        let mut operands = vec![first, self.parse_and()?];
        while self.eat("||") {
            operands.push(self.parse_and()?);
        }
        Some(FilterExpr::Or(operands))
    }

    fn parse_and(&mut self) -> Option<FilterExpr> {
        let first = self.parse_not()?;
        if !self.eat("&&") {
            return Some(first);
        }
        let mut operands = vec![first, self.parse_not()?];
        while self.eat("&&") {
            operands.push(self.parse_not()?);
        }
        Some(FilterExpr::And(operands))
    }

    fn parse_not(&mut self) -> Option<FilterExpr> {
        self.skip_ws();
        // A leading `!` is negation only when it is not the `!=` comparison operator.
        if self.peek() == Some('!') && self.chars.get(self.pos + 1) != Some(&'=') {
            self.pos += 1;
            self.enter()?;
            let inner = self.parse_not();
            self.leave();
            return Some(FilterExpr::Not(Box::new(inner?)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Option<FilterExpr> {
        self.skip_ws();
        if self.eat("(") {
            self.enter()?;
            let inner = self.parse_or();
            self.leave();
            let inner = inner?;
            if !self.eat(")") {
                return None;
            }
            return Some(inner);
        }
        if self.eat("exists") {
            if !self.eat("(") {
                return None;
            }
            let (root, steps) = self.parse_path()?;
            if !self.eat(")") {
                return None;
            }
            return Some(FilterExpr::Exists { root, steps });
        }
        let left = self.parse_operand()?;
        // `operand starts with operand` is a predicate keyword pair, checked before the comparison
        // operators (it shares the operand-then-operator shape).
        if self.eat("starts") {
            if !self.eat("with") {
                return None;
            }
            let prefix = self.parse_operand()?;
            return Some(FilterExpr::StartsWith {
                operand: left,
                prefix,
            });
        }
        // `operand like_regex "pattern" [flag "flags"]` — a regex-match predicate.
        if self.eat("like_regex") {
            let J::String(pattern) = self.parse_literal()? else {
                return None;
            };
            let flags = if self.eat("flag") {
                let J::String(flags) = self.parse_literal()? else {
                    return None;
                };
                flags
            } else {
                String::new()
            };
            let regex = compile_like_regex(&pattern, &flags)?;
            return Some(FilterExpr::LikeRegex {
                operand: left,
                regex,
            });
        }
        let op = self.parse_cmp_op()?;
        let right = self.parse_operand()?;
        Some(FilterExpr::Cmp { left, op, right })
    }

    fn parse_cmp_op(&mut self) -> Option<CmpOp> {
        self.skip_ws();
        for (tok, op) in [
            ("==", CmpOp::Eq),
            ("!=", CmpOp::Ne),
            ("<>", CmpOp::Ne),
            ("<=", CmpOp::Le),
            (">=", CmpOp::Ge),
            ("<", CmpOp::Lt),
            (">", CmpOp::Gt),
        ] {
            if self.eat(tok) {
                return Some(op);
            }
        }
        None
    }

    fn parse_operand(&mut self) -> Option<FilterOperand> {
        self.skip_ws();
        match self.peek() {
            Some('@' | '$') => {
                let (root, steps) = self.parse_path()?;
                Some(FilterOperand::Path { root, steps })
            },
            _ => Some(FilterOperand::Literal(self.parse_literal()?)),
        }
    }

    /// Parse `@`/`$` followed by `.key`, `.*`, `.**`, `.type()`/`.size()`, `[n]`, `[*]`, or `['key']`.
    fn parse_path(&mut self) -> Option<(FilterRoot, Vec<PathStep>)> {
        self.skip_ws();
        let root = match self.peek() {
            Some('@') => FilterRoot::Current,
            Some('$') => FilterRoot::Root,
            _ => return None,
        };
        self.pos += 1;
        let mut steps = Vec::new();
        while let Some(c) = self.peek() {
            match c {
                '.' => {
                    self.pos += 1;
                    if self.peek() == Some('*') {
                        self.pos += 1;
                        // `.**` is recursive descent; `.*` is a single-level wildcard.
                        if self.peek() == Some('*') {
                            self.pos += 1;
                            if self.peek() == Some('{') {
                                return None;
                            }
                            steps.push(PathStep::RecursiveDescent);
                        } else {
                            steps.push(PathStep::Wildcard);
                        }
                        continue;
                    }
                    let mut key = String::new();
                    while let Some(c) = self.peek() {
                        if matches!(c, '.' | '[' | '(' | ' ' | '\t' | '\n' | '\r')
                            || matches!(c, '=' | '!' | '<' | '>' | '&' | '|' | ')')
                        {
                            break;
                        }
                        key.push(c);
                        self.pos += 1;
                    }
                    if key.is_empty() {
                        return None;
                    }
                    // A trailing `()` makes this an item method (`.type()`, `.size()`); else a key.
                    if self.peek() == Some('(') {
                        self.pos += 1;
                        if self.peek() != Some(')') {
                            return None;
                        }
                        self.pos += 1;
                        steps.push(PathStep::Method(item_method(&key)?));
                    } else {
                        steps.push(PathStep::Key(key));
                    }
                },
                '[' => {
                    self.pos += 1;
                    let mut inner = String::new();
                    while let Some(c) = self.peek() {
                        if c == ']' {
                            break;
                        }
                        inner.push(c);
                        self.pos += 1;
                    }
                    if self.peek() != Some(']') {
                        return None;
                    }
                    self.pos += 1;
                    let inner = inner.trim();
                    if inner == "*" {
                        steps.push(PathStep::Wildcard);
                    } else if let Ok(n) = inner.parse::<i64>() {
                        steps.push(PathStep::Index(n));
                    } else if (inner.starts_with('\'') && inner.ends_with('\'') && inner.len() >= 2)
                        || (inner.starts_with('"') && inner.ends_with('"') && inner.len() >= 2)
                    {
                        steps.push(PathStep::Key(inner[1..inner.len() - 1].to_owned()));
                    } else {
                        return None;
                    }
                },
                _ => break,
            }
        }
        Some((root, steps))
    }

    fn parse_literal(&mut self) -> Option<J> {
        self.skip_ws();
        if let Some(quote @ ('"' | '\'')) = self.peek() {
            self.pos += 1;
            let mut s = String::new();
            while let Some(c) = self.peek() {
                self.pos += 1;
                if c == '\\' {
                    if let Some(esc) = self.peek() {
                        self.pos += 1;
                        s.push(esc);
                    }
                } else if c == quote {
                    return Some(J::String(s));
                } else {
                    s.push(c);
                }
            }
            return None;
        }
        if self.eat("true") {
            return Some(J::Bool(true));
        }
        if self.eat("false") {
            return Some(J::Bool(false));
        }
        if self.eat("null") {
            return Some(J::Null);
        }
        let mut num = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E') {
                num.push(c);
                self.pos += 1;
            } else {
                break;
            }
        }
        parse(&num)
    }
}

/// Parse a `jsonpath` filter predicate: unusable if it falls outside the accepted grammar, too deep
/// if it nests past [`MAX_FILTER_DEPTH`].
fn parse_filter(inner: &str) -> Result<FilterExpr, PathQueryError> {
    let mut parser = FilterParser {
        chars: inner.chars().collect(),
        pos: 0,
        depth: 0,
        too_deep: false,
        out_of_stack: false,
    };
    let expr = parser.parse_or();
    if parser.out_of_stack {
        return Err(PathQueryError::OutOfStack);
    }
    if parser.too_deep {
        return Err(PathQueryError::TooDeep(MAX_FILTER_DEPTH));
    }
    let expr = expr.ok_or(PathQueryError::UnusablePath)?;
    parser.skip_ws();
    if parser.pos == parser.chars.len() {
        Ok(expr)
    } else {
        Err(PathQueryError::UnusablePath)
    }
}

/// Why a [`path_query`] did not run. The two are different mistakes by different arguments, and a
/// caller that reports them as one thing names the wrong culprit half the time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathQueryError {
    /// The first argument is not JSON. Nothing to do with the path.
    MalformedDocument,
    /// The second argument is not a `jsonpath` this engine accepts — either malformed, or outside
    /// the supported subset. Both are the caller's to fix, and neither is a reason to skip the
    /// statement, so they share one variant.
    UnusablePath,
    /// The path's filter predicate nests deeper than the engine walks (the limit carried), which
    /// is refused rather than evaluated.
    TooDeep(usize),
    /// The path nests deeper than the stack the statement runs on holds (see [`crate::stack`]).
    OutOfStack,
}

/// `jsonb_path_query(json, path)` — every value in `json` matching the `jsonpath` `path`.
///
/// Each match is canonical JSON text. A `[*]`/`.*` step fans out over children, so the result may
/// hold many matches (or none); a valid path matching nothing yields an empty `Vec`. A failure says
/// which argument was at fault — see [`PathQueryError`].
///
/// # Errors
///
/// [`PathQueryError::MalformedDocument`] if `json` does not parse, or
/// [`PathQueryError::UnusablePath`] if `path` is not a usable `jsonpath`.
pub fn path_query(json: &str, path: &str) -> Result<Vec<String>, PathQueryError> {
    let doc = parse(json).ok_or(PathQueryError::MalformedDocument)?;
    let steps = parse_jsonpath(path)?;
    let matches = apply_steps(vec![doc.clone()], &steps, &doc);
    Ok(matches.iter().map(to_text).collect())
}

/// `jsonb_path_match(json, path)` / the `@@` operator — evaluate `path` as a predicate check against
/// `json` and return its boolean value.
///
/// `Ok(Some(bool))` is the predicate outcome. `Ok(None)` is SQL NULL, returned when the predicate is
/// unknown (a comparison against an incompatible type), or when `path` is a bare accessor expression
/// whose result is not a single boolean value. (A comparison against a path that resolves to nothing
/// is a definite `false`, not unknown.)
///
/// # Errors
///
/// [`PathQueryError::MalformedDocument`] if `json` does not parse, or
/// [`PathQueryError::UnusablePath`] if `path` is neither a usable predicate nor a usable accessor
/// path.
pub fn path_match(json: &str, path: &str) -> Result<Option<bool>, PathQueryError> {
    let doc = parse(json).ok_or(PathQueryError::MalformedDocument)?;
    let trimmed = path.trim();
    // A predicate-check expression (comparison / logical / exists) evaluates to a boolean directly.
    match parse_filter(trimmed) {
        Ok(expr) => return Ok(eval_filter(&expr, &doc, &doc)),
        Err(too_deep @ (PathQueryError::TooDeep(_) | PathQueryError::OutOfStack)) => {
            return Err(too_deep);
        },
        Err(_) => {},
    }
    // Otherwise the argument must be a plain accessor path, which is a boolean check only when it
    // resolves to exactly one boolean value; anything else is not a single boolean, hence NULL.
    let steps = parse_jsonpath(trimmed)?;
    let values = apply_steps(vec![doc.clone()], &steps, &doc);
    Ok(match values.as_slice() {
        [J::Bool(b)] => Some(*b),
        _ => None,
    })
}

/// Walk `steps` over the `current` value set, returning the set of matched values. `root` is the
/// whole document, needed to resolve `$`-rooted operands inside a filter predicate.
fn apply_steps(mut current: Vec<J>, steps: &[PathStep], root: &J) -> Vec<J> {
    for step in steps {
        let mut next = Vec::new();
        for value in current {
            match step {
                PathStep::Key(key) => {
                    if let J::Object(mut map) = value
                        && let Some(child) = map.remove(key)
                    {
                        next.push(child);
                    }
                },
                PathStep::Index(index) => {
                    if let J::Array(arr) = value
                        && let Some(idx) = resolve_index(*index, arr.len())
                        && let Some(elem) = arr.into_iter().nth(idx)
                    {
                        next.push(elem);
                    }
                },
                PathStep::Wildcard => match value {
                    J::Array(arr) => next.extend(arr),
                    // Object values are emitted in `jsonb` key order (length-first, then bytewise),
                    // not the raw map's bytewise order, so `$.*` matches the reference engine even
                    // when the members have keys of differing length.
                    J::Object(map) => {
                        let mut entries: Vec<(String, J)> = map.into_iter().collect();
                        entries.sort_by(|a, b| crate::jsonb::key_order(&a.0, &b.0));
                        next.extend(entries.into_iter().map(|(_, value)| value));
                    },
                    _ => {},
                },
                PathStep::RecursiveDescent => collect_descendants(value, &mut next),
                PathStep::Method(method) => next.push(apply_item_method(*method, value)),
                PathStep::Filter(pred) => {
                    if eval_filter(pred, &value, root) == Some(true) {
                        next.push(value);
                    }
                },
            }
        }
        current = next;
    }
    current
}

/// Apply a total item method to `value`: `.type()` yields the type name as a string; `.size()` yields
/// an array's length, or `1` for any non-array value.
fn apply_item_method(method: ItemMethod, value: J) -> J {
    match method {
        ItemMethod::Type => J::String(
            match value {
                J::Null => "null",
                J::Bool(_) => "boolean",
                J::Number(_) => "number",
                J::String(_) => "string",
                J::Array(_) => "array",
                J::Object(_) => "object",
            }
            .to_owned(),
        ),
        ItemMethod::Size => {
            let size = match value {
                J::Array(arr) => arr.len(),
                _ => 1,
            };
            J::Number(size.into())
        },
    }
}

/// Append `value` and every descendant to `out` in pre-order: the value itself, then each child
/// recursively. Array elements keep their order; object members are visited in `jsonb` key order, so
/// a bare `$.**` yields values in the same order as the reference engine.
fn collect_descendants(value: J, out: &mut Vec<J>) {
    out.push(value.clone());
    match value {
        J::Array(arr) => {
            for elem in arr {
                collect_descendants(elem, out);
            }
        },
        J::Object(map) => {
            let mut entries: Vec<(String, J)> = map.into_iter().collect();
            entries.sort_by(|a, b| crate::jsonb::key_order(&a.0, &b.0));
            for (_, child) in entries {
                collect_descendants(child, out);
            }
        },
        _ => {},
    }
}

/// Evaluate a filter predicate with three-valued logic: `Some(true)` / `Some(false)` / `None`
/// (unknown — e.g. a comparison against an incompatible type). `current` is the item under test (the
/// `@` in the predicate); `root` is the whole document (the `$`).
fn eval_filter(expr: &FilterExpr, current: &J, root: &J) -> Option<bool> {
    crate::stack::grow_if_short(|| eval_filter_step(expr, current, root))
}

/// [`eval_filter`] of one node, with the stack to go on with.
fn eval_filter_step(expr: &FilterExpr, current: &J, root: &J) -> Option<bool> {
    match expr {
        // A chain combines its operands left to right; every operand is evaluated, as the pair was.
        FilterExpr::Or(operands) => operands
            .iter()
            .map(|operand| eval_filter(operand, current, root))
            .reduce(three_or)
            .flatten(),
        FilterExpr::And(operands) => operands
            .iter()
            .map(|operand| eval_filter(operand, current, root))
            .reduce(three_and)
            .flatten(),
        FilterExpr::Not(a) => eval_filter(a, current, root).map(|v| !v),
        FilterExpr::Exists { root: r, steps } => {
            let start = filter_start(*r, current, root);
            Some(!apply_steps(vec![start], steps, root).is_empty())
        },
        FilterExpr::Cmp { left, op, right } => {
            let ls = operand_values(left, current, root);
            let rs = operand_values(right, current, root);
            existential_compare(&ls, *op, &rs)
        },
        FilterExpr::StartsWith { operand, prefix } => {
            let ls = operand_values(operand, current, root);
            let ps = operand_values(prefix, current, root);
            existential_starts_with(&ls, &ps)
        },
        FilterExpr::LikeRegex { operand, regex } => {
            existential_like_regex(&operand_values(operand, current, root), regex)
        },
    }
}

/// Existential `like_regex` over the operand set, with the same three-valued rules as
/// [`existential_compare`]: true if any string value matches the regex; unknown if a value was not a
/// string (a suppressed error); otherwise false.
fn existential_like_regex(left: &[J], regex: &regex::Regex) -> Option<bool> {
    let mut saw_error = false;
    for l in left {
        match l {
            J::String(s) => {
                if regex.is_match(s) {
                    return Some(true);
                }
            },
            _ => saw_error = true,
        }
    }
    if saw_error { None } else { Some(false) }
}

/// Existential `starts with` over the cross product, with the same three-valued rules as
/// [`existential_compare`]: true if any left string begins with any prefix string; unknown if a pair
/// had a non-string operand (a suppressed error); otherwise false.
fn existential_starts_with(left: &[J], prefixes: &[J]) -> Option<bool> {
    let mut saw_error = false;
    for l in left {
        for p in prefixes {
            match (l, p) {
                (J::String(s), J::String(prefix)) => {
                    if s.starts_with(prefix.as_str()) {
                        return Some(true);
                    }
                },
                _ => saw_error = true,
            }
        }
    }
    if saw_error { None } else { Some(false) }
}

/// The value a `@`/`$`-rooted filter path starts walking from.
fn filter_start(root: FilterRoot, current: &J, doc: &J) -> J {
    match root {
        FilterRoot::Current => current.clone(),
        FilterRoot::Root => doc.clone(),
    }
}

/// Resolve a filter operand to the set of JSON values it denotes.
fn operand_values(operand: &FilterOperand, current: &J, root: &J) -> Vec<J> {
    match operand {
        FilterOperand::Path { root: r, steps } => {
            apply_steps(vec![filter_start(*r, current, root)], steps, root)
        },
        FilterOperand::Literal(value) => vec![value.clone()],
    }
}

/// Three-valued AND: true only if both true, false if either is false, else unknown.
const fn three_and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// Three-valued OR: true if either is true, false only if both false, else unknown.
const fn three_or(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// Existential comparison over the cross product of both operand sets, with three-valued logic:
///
/// - **true** if any pair satisfies `op` (true wins outright);
/// - else **unknown** if any pair was incomparable — a type mismatch or a container operand raises an
///   error that the predicate suppresses to unknown, and unknown outranks a definite false;
/// - else **false** — every pair was comparable and none matched, *including* the empty case (a path
///   that resolved to nothing has no matching pair, so the comparison is definitely false).
fn existential_compare(left: &[J], op: CmpOp, right: &[J]) -> Option<bool> {
    let mut saw_error = false;
    for l in left {
        for r in right {
            match compare_pair(l, op, r) {
                Some(true) => return Some(true),
                Some(false) => {},
                None => saw_error = true,
            }
        }
    }
    if saw_error { None } else { Some(false) }
}

/// Compare one scalar pair under `op`. `None` when the pair is not comparable under that operator
/// (a container operand, or type-mismatched operands for an ordered comparison).
fn compare_pair(left: &J, op: CmpOp, right: &J) -> Option<bool> {
    match op {
        CmpOp::Eq => scalar_eq(left, right),
        CmpOp::Ne => scalar_eq(left, right).map(|equal| !equal),
        CmpOp::Lt => scalar_ord(left, right).map(|o| o == std::cmp::Ordering::Less),
        CmpOp::Le => scalar_ord(left, right).map(|o| o != std::cmp::Ordering::Greater),
        CmpOp::Gt => scalar_ord(left, right).map(|o| o == std::cmp::Ordering::Greater),
        CmpOp::Ge => scalar_ord(left, right).map(|o| o != std::cmp::Ordering::Less),
    }
}

/// Equality of two JSON scalars of a matching type: `Some(true/false)` only when both are numbers,
/// both strings, both booleans, or both null. Any other pairing — a container operand, or two scalars
/// of different types — is not comparable in a predicate and yields `None` (unknown), matching the
/// reference engine, where a cross-type comparison is a suppressed error rather than a plain false.
fn scalar_eq(left: &J, right: &J) -> Option<bool> {
    match (left, right) {
        (J::Number(a), J::Number(b)) => Some(match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => a.to_string() == b.to_string(),
        }),
        (J::String(a), J::String(b)) => Some(a == b),
        (J::Bool(a), J::Bool(b)) => Some(a == b),
        (J::Null, J::Null) => Some(true),
        _ => None,
    }
}

/// Ordering of two JSON scalars of the same comparable type: `None` unless both are numbers, both
/// strings, or both booleans.
fn scalar_ord(left: &J, right: &J) -> Option<std::cmp::Ordering> {
    match (left, right) {
        (J::Number(a), J::Number(b)) => a.as_f64()?.partial_cmp(&b.as_f64()?),
        (J::String(a), J::String(b)) => Some(a.cmp(b)),
        (J::Bool(a), J::Bool(b)) => Some(a.cmp(b)),
        _ => None,
    }
}

/// Follow a `#>`/`#>>` path through `value`: each step indexes an object by key, or an array by the
/// (possibly negative) integer the step parses to. `None` if a step does not resolve.
fn navigate(value: J, path: &[&str]) -> Option<J> {
    let mut cur = value;
    for step in path {
        cur = match cur {
            J::Object(mut map) => map.remove(*step)?,
            J::Array(mut arr) => {
                let idx = resolve_index(step.parse::<i64>().ok()?, arr.len())?;
                arr.swap_remove(idx)
            },
            _ => return None,
        };
    }
    Some(cur)
}

/// Render a JSON value as SQL text: a string yields its raw contents, a container renders in the
/// spaced display form (`[1, 2, 3]`, `{"a": 1}`) the reference engine uses for an extracted
/// object/array, and every other scalar its JSON form.
fn scalar_text(v: &J) -> String {
    match v {
        J::String(s) => s.clone(),
        other @ (J::Object(_) | J::Array(_)) => display_form(&to_text(other)),
        other => to_text(other),
    }
}

/// Like [`scalar_text`], but a JSON `null` becomes SQL `NULL` (`None`) rather than the text
/// `"null"`. The `->>` / `#>>` text accessors return SQL NULL for a JSON null, so an `IS NULL`
/// test on an extracted-text value behaves as expected.
fn scalar_text_opt(v: &J) -> Option<String> {
    match v {
        J::Null => None,
        other => Some(scalar_text(other)),
    }
}

/// Resolve a possibly-negative index against `len`; `None` if out of range.
fn resolve_index(index: i64, len: usize) -> Option<usize> {
    if index >= 0 {
        usize::try_from(index).ok().filter(|&i| i < len)
    } else {
        // -1 is the last element. `unsigned_abs` avoids the overflow that `-index` hits at
        // `i64::MIN` (negation would panic in debug / wrap in release).
        let from_end = usize::try_from(index.unsigned_abs()).ok()?;
        len.checked_sub(from_end)
    }
}

/// Whether every JSON object in `text` has unique keys, checked **recursively** at every nesting
/// depth (the `WITH UNIQUE KEYS` check of the `IS JSON` predicate).
///
/// `Some(true)` when no object anywhere has a duplicate key, `Some(false)` when at least one does,
/// and `None` when `text` is not valid JSON. A non-object (array/scalar) is trivially unique.
///
/// `serde_json`'s object model is a map that COLLAPSES duplicate keys on the way in, so
/// [`parse`]/[`canonicalize`] cannot see them — this walks the **raw** text instead, tracking each
/// object's keys as it goes. It is intentionally permissive on scalar syntax (numbers, literals,
/// string escapes): validity is established separately by [`parse`], and this scanner only needs to
/// locate object boundaries and their keys.
#[must_use]
pub(crate) fn has_unique_keys_recursive(text: &str) -> Option<bool> {
    let mut scanner = RawScanner {
        bytes: text.as_bytes(),
        pos: 0,
    };
    scanner.skip_ws();
    let unique = scanner.scan_value()?;
    scanner.skip_ws();
    // Trailing non-whitespace means the text is not a single JSON value.
    if scanner.pos != scanner.bytes.len() {
        return None;
    }
    Some(unique)
}

/// A minimal cursor over raw JSON bytes for [`has_unique_keys_recursive`]. Structural characters
/// (`{}[]":,`) are ASCII, and UTF-8 continuation bytes never collide with them, so byte scanning is
/// safe for multi-byte string contents.
struct RawScanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl RawScanner<'_> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    /// Scan one JSON value, returning whether it (and every nested object) has unique keys, or
    /// `None` on any structural parse error.
    fn scan_value(&mut self) -> Option<bool> {
        self.skip_ws();
        match self.bytes.get(self.pos)? {
            b'{' => self.scan_object(),
            b'[' => self.scan_array(),
            b'"' => self.scan_string().map(|()| true),
            // Scalars (numbers, `true`/`false`/`null`) carry no keys; consume the run of characters
            // that can form one. Fine-grained validity is `parse`'s job, not this scanner's.
            _ => {
                let start = self.pos;
                while let Some(&b) = self.bytes.get(self.pos) {
                    if matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                        break;
                    }
                    self.pos += 1;
                }
                (self.pos > start).then_some(true)
            },
        }
    }

    /// Scan an object (cursor on the opening `{`), returning whether it and its children have unique
    /// keys. A duplicate key anywhere makes the whole subtree non-unique, but scanning continues so
    /// the full document is still validated structurally.
    fn scan_object(&mut self) -> Option<bool> {
        self.pos += 1; // consume `{`
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Some(true);
        }
        let mut keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut unique = true;
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b'"') {
                return None;
            }
            let key = self.take_string()?;
            if !keys.insert(key) {
                unique = false;
            }
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return None;
            }
            self.pos += 1; // consume `:`
            unique &= self.scan_value()?;
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => {
                    self.pos += 1;
                },
                Some(&b'}') => {
                    self.pos += 1;
                    return Some(unique);
                },
                _ => return None,
            }
        }
    }

    /// Scan an array (cursor on the opening `[`), returning whether every element subtree is unique.
    fn scan_array(&mut self) -> Option<bool> {
        self.pos += 1; // consume `[`
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Some(true);
        }
        let mut unique = true;
        loop {
            unique &= self.scan_value()?;
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => {
                    self.pos += 1;
                },
                Some(&b']') => {
                    self.pos += 1;
                    return Some(unique);
                },
                _ => return None,
            }
        }
    }

    /// Consume a string (cursor on the opening `"`), discarding the value.
    fn scan_string(&mut self) -> Option<()> {
        self.take_string().map(|_| ())
    }

    /// Consume a string (cursor on the opening `"`) and return its decoded-enough key text. Only the
    /// two escapes that matter for delimiting — `\"` and `\\` — are unescaped; other escapes are kept
    /// verbatim, which is enough to compare object keys for equality (any two source keys that are
    /// byte-identical stay equal, and distinct ones stay distinct).
    fn take_string(&mut self) -> Option<String> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return None;
        }
        self.pos += 1; // consume opening `"`
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            match b {
                b'\\' => {
                    // Skip the escape introducer and the escaped byte (so a `\"` does not end the
                    // string and a `\\` is consumed as a pair).
                    self.pos += 2;
                },
                b'"' => {
                    let raw = self.bytes.get(start..self.pos)?;
                    self.pos += 1; // consume closing `"`
                    return Some(String::from_utf8_lossy(raw).into_owned());
                },
                _ => self.pos += 1,
            }
        }
        None // unterminated string
    }
}

/// Recursive JSONB containment (`@>`): objects must match key-by-key, arrays must have every
/// right element contained in some left element, scalars must be equal.
fn value_contains(a: &J, b: &J) -> bool {
    match (a, b) {
        (J::Object(am), J::Object(bm)) => bm
            .iter()
            .all(|(k, bv)| am.get(k).is_some_and(|av| value_contains(av, bv))),
        (J::Array(aa), J::Array(ba)) => ba
            .iter()
            .all(|bv| aa.iter().any(|av| value_contains(av, bv))),
        // An array contains a non-array scalar when some element matches it (containment semantics).
        (J::Array(aa), scalar) => aa.iter().any(|av| value_contains(av, scalar)),
        _ => a == b,
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "unit-test assertions unwrap known-good inputs"
)]
mod tests {
    use super::*;

    // --- the number path before the canonical-integer fast path, kept as the reference ----------

    /// Number normalization as it was: every literal through the decimal round trip.
    fn earlier_normalize_numbers(value: &mut J) {
        match value {
            J::Number(n) => {
                if let Some(canonical) = crate::jsonb::normalize_number(&n.to_string())
                    && let Ok(parsed) = serde_json::from_str::<serde_json::Number>(&canonical)
                {
                    *n = parsed;
                }
            },
            J::Array(items) => items.iter_mut().for_each(earlier_normalize_numbers),
            J::Object(map) => map.values_mut().for_each(earlier_normalize_numbers),
            _ => {},
        }
    }

    /// The canonical writer as it was: keys and scalars rendered by `serde_json`, one string each.
    fn earlier_write_canonical(v: &J, out: &mut String) {
        match v {
            J::Object(map) => {
                let mut entries: Vec<(&String, &J)> = map.iter().collect();
                entries.sort_by(|a, b| crate::jsonb::key_order(a.0, b.0));
                out.push('{');
                for (i, (key, val)) in entries.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(&J::String(key.clone())).unwrap());
                    out.push(':');
                    earlier_write_canonical(val, out);
                }
                out.push('}');
            },
            J::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    earlier_write_canonical(item, out);
                }
                out.push(']');
            },
            scalar => out.push_str(&serde_json::to_string(scalar).unwrap()),
        }
    }

    fn earlier_parse(s: &str) -> Option<J> {
        let mut value: J = serde_json::from_str(s).ok()?;
        earlier_normalize_numbers(&mut value);
        Some(value)
    }

    fn earlier_canonicalize(s: &str) -> Option<String> {
        let mut out = String::new();
        earlier_write_canonical(&earlier_parse(s)?, &mut out);
        Some(out)
    }

    /// The binary `jsonb` number text as it was.
    fn earlier_number_text(raw: &str) -> String {
        crate::jsonb::normalize_number(raw).unwrap_or_else(|| raw.to_owned())
    }

    /// xorshift64*, so every generated input reproduces from its seed.
    struct Gen(u64);

    impl Gen {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn digits(&mut self, out: &mut String, count: u64, leading_nonzero: bool) {
            for i in 0..count {
                let low = u64::from(leading_nonzero && i == 0);
                out.push(char::from(
                    b'0' + u8::try_from(low + self.below(10 - low)).unwrap(),
                ));
            }
        }

        /// A valid JSON number literal: integers of every length around the 64-bit boundary, `0`
        /// and `-0`, fractions, and exponents (some far beyond what a decimal holds).
        fn number(&mut self) -> String {
            const EDGES: &[&str] = &[
                "0",
                "-0",
                "-0.0",
                "0.0",
                "1.50",
                "1e3",
                "1E+3",
                "-1e-3",
                "0e0",
                "-0e5",
                "10",
                "-10",
                "999999999999999999",
                "1000000000000000000",
                "-1000000000000000000",
                "9223372036854775807",
                "-9223372036854775808",
                "9223372036854775808",
                "-9223372036854775809",
                "9999999999999999999",
                "18446744073709551616",
                "1234567890123456789012345678901234567890",
                "-1234567890123456789012345678901234567890",
                "1e400",
                "-1e-400",
                "123456789012345678901234567890e10",
            ];
            if self.below(8) == 0 {
                let edge = usize::try_from(self.below(EDGES.len() as u64)).unwrap();
                return EDGES[edge].to_owned();
            }
            let mut out = String::new();
            if self.below(5) < 2 {
                out.push('-');
            }
            if self.below(6) == 0 {
                out.push('0');
            } else {
                let len = match self.below(4) {
                    0 => 1 + self.below(3),
                    1 => 17 + self.below(5),
                    _ => 1 + self.below(25),
                };
                self.digits(&mut out, len, true);
            }
            if self.below(4) == 0 {
                out.push('.');
                let len = 1 + self.below(20);
                self.digits(&mut out, len, false);
            }
            if self.below(5) == 0 {
                out.push(if self.below(2) == 0 { 'e' } else { 'E' });
                match self.below(3) {
                    0 => out.push('+'),
                    1 => out.push('-'),
                    _ => {},
                }
                let len = 1 + self.below(3);
                self.digits(&mut out, len, false);
            }
            out
        }

        fn space(&mut self, out: &mut String) {
            if self.below(4) == 0 {
                out.push_str([" ", "\n", "\t ", "\r\n  "][usize::try_from(self.below(4)).unwrap()]);
            }
        }

        fn string(&mut self, out: &mut String) {
            const PIECES: &[&str] = &[
                "a",
                "key",
                "é",
                "日本",
                "\\\"",
                "\\\\",
                "\\n",
                "\\u0000",
                "\\u001f",
                "\\u00e9",
                "\\ud83d\\ude00",
                "\\/",
                "\u{7f}",
                "😀",
                " ",
                "1",
            ];
            out.push('"');
            for _ in 0..self.below(5) {
                out.push_str(PIECES[usize::try_from(self.below(PIECES.len() as u64)).unwrap()]);
            }
            out.push('"');
        }

        /// A JSON document mixing every kind of value, nested a few levels, with white space
        /// between tokens and repeated keys.
        fn value(&mut self, depth: u32, out: &mut String) {
            self.space(out);
            match self.below(if depth == 0 { 4 } else { 9 }) {
                0 | 3 | 4 | 5 => out.push_str(&self.number()),
                1 => self.string(out),
                2 => {
                    out.push_str(
                        ["true", "false", "null"][usize::try_from(self.below(3)).unwrap()],
                    );
                },
                6 | 7 => {
                    out.push('[');
                    for i in 0..self.below(6) {
                        if i > 0 {
                            out.push(',');
                        }
                        self.value(depth - 1, out);
                    }
                    self.space(out);
                    out.push(']');
                },
                _ => {
                    out.push('{');
                    for i in 0..self.below(5) {
                        if i > 0 {
                            out.push(',');
                        }
                        self.space(out);
                        if self.below(3) == 0 {
                            out.push_str("\"k\"");
                        } else {
                            self.string(out);
                        }
                        self.space(out);
                        out.push(':');
                        self.value(depth - 1, out);
                    }
                    self.space(out);
                    out.push('}');
                },
            }
            self.space(out);
        }
    }

    /// Differential test of the number fast path against the earlier path over generated input:
    /// for every number literal the canonical text, the parsed tree and the binary `jsonb` number
    /// text are identical, and for every generated document `parse` and `canonicalize` are, byte
    /// for byte. Both kinds of number (kept as written, normalized) occur many times.
    #[test]
    fn canonical_integers_kept_as_written_match_the_decimal_round_trip() {
        let mut generator = Gen(0x9e37_79b9_7f4a_7c15);
        let (mut kept, mut normalized) = (0_u32, 0_u32);
        for _ in 0..200_000 {
            let literal = generator.number();
            if is_canonical_integer(&literal) {
                kept += 1;
            } else {
                normalized += 1;
            }
            assert_eq!(
                canonicalize(&literal),
                earlier_canonicalize(&literal),
                "literal {literal}"
            );
            assert_eq!(
                parse(&literal),
                earlier_parse(&literal),
                "literal {literal}"
            );
            let number: serde_json::Number = serde_json::from_str(&literal).unwrap();
            let mut expected = vec![crate::jsonb::TAG, 3];
            let text = earlier_number_text(&number.to_string());
            expected.extend_from_slice(&u32::try_from(text.len()).unwrap().to_le_bytes());
            expected.extend_from_slice(text.as_bytes());
            assert_eq!(
                crate::jsonb::encode(&J::Number(number)),
                expected,
                "binary jsonb of {literal}"
            );
        }
        assert!(
            kept > 50_000 && normalized > 50_000,
            "{kept} kept, {normalized} normalized"
        );
        for _ in 0..20_000 {
            let mut doc = String::new();
            generator.value(4, &mut doc);
            assert_eq!(
                canonicalize(&doc),
                earlier_canonicalize(&doc),
                "document {doc}"
            );
            assert_eq!(parse(&doc), earlier_parse(&doc), "document {doc}");
            assert!(
                canonicalize(&doc).is_some(),
                "generated document is valid: {doc}"
            );
        }
    }

    /// The literals at the edges: what is kept as written and what still goes through the round
    /// trip, with the text each one ends as.
    #[test]
    fn canonical_integer_edges() {
        for raw in [
            "0",
            "7",
            "-7",
            "10",
            "9223372036854775807",
            "-9223372036854775808",
        ] {
            assert!(is_canonical_integer(raw), "{raw} is canonical");
            assert_eq!(canonicalize(raw).as_deref(), Some(raw));
        }
        for raw in [
            "-0",
            "",
            "-",
            "01",
            "-01",
            "1.0",
            "1e3",
            "9223372036854775808",
            "-9223372036854775809",
            "12345678901234567890",
        ] {
            assert!(!is_canonical_integer(raw), "{raw:?} is not canonical");
        }
        assert_eq!(canonicalize("-0").as_deref(), Some("0"));
        assert_eq!(canonicalize("1e3").as_deref(), Some("1000"));
        assert_eq!(
            canonicalize("[1, -0, 1.50, 9223372036854775808, 1e400]").as_deref(),
            Some("[1,0,1.50,9223372036854775808,1e+400]")
        );
    }

    /// The tree of a document is counted from its text by what each array, object, string and
    /// number takes; a short text by its length; a text past the depth the parser reads as what was
    /// read before it gave up.
    #[test]
    fn a_documents_tree_is_counted_from_its_text() {
        let objects = format!("[{}]", vec![r#"{"a":1,"b":2}"#; 4096].join(","));
        let tree = tree_size(&objects);
        // One node per object, two keys and two numbers of one byte, a vector of 4096 slots.
        let each = block(LEAF_NODE) + 4 * block(1);
        assert_eq!(
            tree.bytes,
            4096 * each + block(4096 * SLOT) + block(4096 * SLOT) / 2
        );
        assert_eq!(tree.members, 4096);
        let nested = format!("[{}]", vec!["[[[1]]]"; 2048].join(","));
        assert_eq!(
            tree_size(&nested).bytes,
            2048 * (3 * block(4 * SLOT) + block(1)) + block(2048 * SLOT) * 3 / 2
        );
        // A wide object splits into nodes of at least five members each.
        let wide = format!(
            "{{{}}}",
            (0..2000)
                .map(|i| format!("\"k{i:04}\":{i}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let tree = tree_size(&wide);
        assert_eq!(tree.members, 2000);
        assert!(tree.bytes >= 400 * block(LEAF_NODE), "{tree:?}");
        // A long string is about its text; escapes are part of it.
        let string = format!("[\"{}\\\"{}\"]", "x".repeat(5000), "y".repeat(5000));
        assert_eq!(
            tree_size(&string).bytes,
            block(string.len() - 4) + block(4 * SLOT) * 3 / 2
        );
        // A number with an exponent is written out in full once read.
        let exponents = format!("[{}]", vec!["1e-250"; 1000].join(","));
        assert_eq!(
            tree_size(&exponents).bytes,
            1000 * block(NUMBER_TEXT) + block(1024 * SLOT) * 3 / 2
        );
        // Empty containers, true, false and null allocate nothing beyond their slot.
        let many = format!("[{}]", vec!["{},[],true,false,null"; 1000].join(","));
        assert_eq!(tree_size(&many).bytes, block(8192 * SLOT) * 3 / 2);
        // A short text is counted at the most any text of its length takes.
        assert_eq!(tree_size("[1,2]").bytes, 5 * TREE_BYTES_PER_BYTE);
        const { assert!(TREE_SCANNED_FROM * TREE_BYTES_PER_BYTE < crate::memory::LARGE_BLOCK) };
        // The parser reads 127 levels and gives up past them; so does the count.
        let deep = |levels: usize| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
        assert!(parse(&deep(PARSE_DEPTH)).is_some());
        assert!(parse(&deep(PARSE_DEPTH + 1)).is_none());
        let too_deep = format!("{}{}", deep(PARSE_DEPTH + 1), " ".repeat(TREE_SCANNED_FROM));
        assert_eq!(
            tree_size(&too_deep).bytes,
            block(too_deep.len()),
            "the empty arrays read before it gave up hold nothing"
        );
    }

    /// A string escaped straight into a document is what the parser's own writer makes of it.
    #[test]
    fn a_string_is_escaped_as_the_writer_escapes_it() {
        let mut every_byte: String = (0u8..0x80).map(char::from).collect();
        every_byte.push_str("\u{e9}\u{1f600}\u{7f}\u{2028}");
        for text in [
            "",
            "plain",
            "a \"quoted\" \\ path",
            "tab\tline\nfeed\r\u{8}\u{c}",
            "\u{1}\u{1f}\u{0}",
            every_byte.as_str(),
            "\"\"\"",
            "ends with \\",
        ] {
            let mut out = String::from("x");
            append_string(text, &mut out);
            assert_eq!(
                out,
                format!("x{}", serde_json::to_string(text).unwrap()),
                "{text:?}"
            );
            assert_eq!(out[1..], string_literal(text));
        }
    }

    /// An object built from pairs writes its keys in canonical order and keeps the last value of a
    /// key given twice, as a map built from the pairs does.
    #[test]
    fn an_objects_members_are_ordered_as_its_map_holds_them() {
        let pairs = vec![
            ("bb".to_owned(), 1),
            ("a".to_owned(), 2),
            ("bb".to_owned(), 3),
            ("c".to_owned(), 4),
            ("a".to_owned(), 5),
        ];
        let map: serde_json::Map<String, J> = pairs
            .iter()
            .map(|(k, v)| (k.clone(), J::from(*v)))
            .collect();
        let expected = to_text(&J::Object(map));
        let ordered = members_in_order(pairs);
        let written = format!(
            "{{{}}}",
            ordered
                .iter()
                .map(|(k, v)| format!("{}:{v}", string_literal(k)))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(written, expected);
        assert_eq!(written, r#"{"a":5,"c":4,"bb":3}"#);
    }

    /// A `&&` or `||` chain of many thousands of comparisons is one node: the predicate parses and
    /// evaluates without recursing once per operand. Nesting (`!`, parenthesized groups) is bounded,
    /// and a predicate past the bound is refused as too deep rather than walked. Run with the stack
    /// a statement has, as every path query runs.
    #[test]
    fn filter_chains_are_flat_and_nesting_is_bounded() {
        crate::stack::with_statement_stack(filter_chains_are_flat_and_nesting_is_bounded_here);
    }

    fn filter_chains_are_flat_and_nesting_is_bounded_here() {
        let n = 20_000;
        let ands = std::iter::repeat_n("@ > 0", n)
            .collect::<Vec<_>>()
            .join(" && ");
        assert_eq!(path_match("1", &ands), Ok(Some(true)));
        assert_eq!(
            path_query("[1]", &format!("$[*] ? ({ands})")),
            Ok(vec!["1".to_owned()])
        );
        let ors = std::iter::repeat_n("@ > 5", n)
            .collect::<Vec<_>>()
            .join(" || ");
        assert_eq!(path_match("1", &ors), Ok(Some(false)));
        let mixed = format!("{ors} || @ == 1");
        assert_eq!(path_match("1", &mixed), Ok(Some(true)));
        // Each `!(` nests twice: the negation and the group.
        let nested_not = |n: usize| format!("{}@ > 0{}", "!(".repeat(n), ")".repeat(n));
        assert_eq!(
            path_match("1", &nested_not(MAX_FILTER_DEPTH / 2)),
            Ok(Some(true))
        );
        let nots = |n: usize| format!("{}@ > 0", "!".repeat(n));
        assert_eq!(path_match("1", &nots(MAX_FILTER_DEPTH)), Ok(Some(true)));
        for deep in [
            nested_not(MAX_FILTER_DEPTH / 2 + 1),
            nested_not(20_000),
            nots(MAX_FILTER_DEPTH + 1),
            format!(
                "{}@ > 0{}",
                "(".repeat(MAX_FILTER_DEPTH + 1),
                ")".repeat(MAX_FILTER_DEPTH + 1)
            ),
        ] {
            let too_deep = PathQueryError::TooDeep(MAX_FILTER_DEPTH);
            assert_eq!(path_match("1", &deep), Err(too_deep));
            assert_eq!(
                path_query("[1]", &format!("$[*] ? ({deep})")),
                Err(too_deep)
            );
            assert_eq!(path_query("[1]", &format!("$ ? ({deep})")), Err(too_deep));
        }
        // A `!=` is a comparison, not a negation, and the parenthesized group a path step keeps.
        assert_eq!(
            path_match("1", "@ != 2 && (@ == 1 || @ == 3)"),
            Ok(Some(true))
        );
    }

    #[test]
    fn canonicalize_sorts_keys_and_strips_whitespace() {
        assert_eq!(
            canonicalize(r#"{ "b": 2, "a": 1 }"#).unwrap(),
            r#"{"a":1,"b":2}"#
        );
        assert!(canonicalize("not json").is_none());
        assert_eq!(canonicalize("[1, 2,3]").unwrap(), "[1,2,3]");
    }

    #[test]
    fn display_form_spaces_after_colons_and_commas_outside_strings() {
        assert_eq!(display_form(r#"{"a":1,"b":2}"#), r#"{"a": 1, "b": 2}"#);
        assert_eq!(display_form("[1,2,3]"), "[1, 2, 3]");
        assert_eq!(
            display_form(r#"{"a":{"b":7},"c":[1,2]}"#),
            r#"{"a": {"b": 7}, "c": [1, 2]}"#
        );
        // A colon/comma inside a string value is left untouched.
        assert_eq!(display_form(r#"{"k":"a,b:c"}"#), r#"{"k": "a,b:c"}"#);
        // An escaped quote does not end the string early.
        assert_eq!(display_form(r#"{"k":"a\"b,c"}"#), r#"{"k": "a\"b,c"}"#);
    }

    #[test]
    fn arrow_get_field_and_index() {
        let j = r#"{"a":{"x":1},"b":[10,20,30]}"#;
        assert_eq!(get_field(j, "a").unwrap(), r#"{"x":1}"#);
        assert_eq!(get_field(j, "missing"), None);
        let arr = get_field(j, "b").unwrap();
        assert_eq!(get_index(&arr, 1).unwrap(), "20");
        assert_eq!(get_index(&arr, -1).unwrap(), "30");
        assert_eq!(get_index(&arr, 5), None);
    }

    #[test]
    fn arrow_text_unquotes_strings() {
        let j = r#"{"name":"alice","age":30}"#;
        assert_eq!(get_field_text(j, "name").unwrap(), "alice"); // unquoted
        assert_eq!(get_field_text(j, "age").unwrap(), "30");
    }

    #[test]
    fn containment() {
        assert_eq!(contains(r#"{"a":1,"b":2}"#, r#"{"a":1}"#), Some(true));
        assert_eq!(contains(r#"{"a":1}"#, r#"{"a":2}"#), Some(false));
        assert_eq!(contains("[1,2,3]", "[3,1]"), Some(true));
        assert_eq!(contains("[1,2,3]", "2"), Some(true));
        assert_eq!(contains("[1,2,3]", "[4]"), Some(false));
    }

    #[test]
    fn array_elements_yields_each_element() {
        assert_eq!(
            array_elements("[1,2,3]").unwrap(),
            vec!["1".to_owned(), "2".to_owned(), "3".to_owned()]
        );
        assert_eq!(array_elements("[]").unwrap(), Vec::<String>::new());
        // Objects/scalars are not arrays → None (no rows).
        assert!(array_elements(r#"{"a":1}"#).is_none());
        assert!(array_elements("42").is_none());
    }

    #[test]
    fn path_query_supports_the_jsonpath_subset() {
        let doc = r#"{"items":[{"n":1},{"n":2},{"n":3}],"meta":{"k":"v"}}"#;
        // Root.
        assert_eq!(path_query(doc, "$").unwrap().len(), 1);
        // Object member chain.
        assert_eq!(
            path_query(doc, "$.meta.k").unwrap(),
            vec![r#""v""#.to_owned()]
        );
        // Array index.
        assert_eq!(
            path_query(doc, "$.items[1]").unwrap(),
            vec![r#"{"n":2}"#.to_owned()]
        );
        // Wildcard fans out, then a member step maps each.
        assert_eq!(
            path_query(doc, "$.items[*].n").unwrap(),
            vec!["1".to_owned(), "2".to_owned(), "3".to_owned()]
        );
        // Quoted key.
        assert_eq!(
            path_query(doc, "$['meta']['k']").unwrap(),
            vec![r#""v""#.to_owned()]
        );
        // `.*` fans out over object values (two members here).
        assert_eq!(path_query(doc, "$.*").unwrap().len(), 2);
        // `.*` emits object values in jsonb key order (length-first, then bytewise) — here `b`, `z`,
        // `aa` — not the raw bytewise `aa`, `b`, `z`.
        assert_eq!(
            path_query(r#"{"aa":1,"z":2,"b":3}"#, "$.*").unwrap(),
            vec!["3".to_owned(), "2".to_owned(), "1".to_owned()]
        );
        // Valid path, no match: an empty result, not a failure.
        assert_eq!(path_query(doc, "$.nope").unwrap(), Vec::<String>::new());
        // Unsupported syntax and a malformed path are one outcome: the path is unusable.
        assert_eq!(path_query(doc, "items"), Err(PathQueryError::UnusablePath));
        assert_eq!(path_query(doc, "$..n"), Err(PathQueryError::UnusablePath));
        // A malformed *document* is a different mistake from a malformed *path*, and the caller
        // reports them in different classes, so the distinction is pinned here.
        assert_eq!(
            path_query("not json", "$"),
            Err(PathQueryError::MalformedDocument)
        );
    }

    #[test]
    fn path_query_filters_match_the_reference_engine() {
        // Numeric comparisons keep the qualifying elements.
        assert_eq!(
            path_query("[1,2,3,4]", "$[*] ? (@ > 2)").unwrap(),
            vec!["3".to_owned(), "4".to_owned()]
        );
        assert_eq!(
            path_query("[1,2,3]", "$[*] ? (@ != 2)").unwrap(),
            vec!["1".to_owned(), "3".to_owned()]
        );
        assert_eq!(
            path_query("[1,2,3]", "$[*] ? (@ <= 2)").unwrap(),
            vec!["1".to_owned(), "2".to_owned()]
        );
        // String equality against a double-quoted literal.
        assert_eq!(
            path_query(r#"[{"s":"x"},{"s":"y"}]"#, r#"$[*] ? (@.s == "x")"#).unwrap(),
            vec![r#"{"s":"x"}"#.to_owned()]
        );
        // Boolean OR / NOT / AND, and a nested-key accessor.
        assert_eq!(
            path_query("[1,2,3,4]", "$[*] ? (@ < 2 || @ > 3)").unwrap(),
            vec!["1".to_owned(), "4".to_owned()]
        );
        assert_eq!(
            path_query("[1,2,3]", "$[*] ? (!(@ == 2))").unwrap(),
            vec!["1".to_owned(), "3".to_owned()]
        );
        assert_eq!(
            path_query(r#"[{"a":{"b":5}}]"#, "$[*] ? (@.a.b == 5)").unwrap(),
            vec![r#"{"a":{"b":5}}"#.to_owned()]
        );
        assert_eq!(
            path_query(
                r#"[{"n":5,"ok":true},{"n":1,"ok":true}]"#,
                "$[*] ? (@.n > 2 && @.ok == true)"
            )
            .unwrap(),
            vec![r#"{"n":5,"ok":true}"#.to_owned()]
        );
        // A filter then a further step, and a filter that keeps nothing.
        assert_eq!(
            path_query(r#"{"a":[1,2,3]}"#, "$.a[*] ? (@ > 2)").unwrap(),
            vec!["3".to_owned()]
        );
        assert_eq!(
            path_query("[1,2,3]", "$[*] ? (@ > 9)").unwrap(),
            Vec::<String>::new()
        );
        // `starts with`: a string-prefix predicate; a non-string operand is unknown (dropped).
        assert_eq!(
            path_query(r#"["foo","bar","baz"]"#, r#"$[*] ? (@ starts with "ba")"#).unwrap(),
            vec![r#""bar""#.to_owned(), r#""baz""#.to_owned()]
        );
        // `like_regex`: an anchored pattern, and a case-insensitive `flag "i"`.
        assert_eq!(
            path_query(r#"["abc","xyz","a1c"]"#, r#"$[*] ? (@ like_regex "^a.c$")"#).unwrap(),
            vec![r#""abc""#.to_owned(), r#""a1c""#.to_owned()]
        );
        assert_eq!(
            path_query(
                r#"["ABC","abc"]"#,
                r#"$[*] ? (@ like_regex "abc" flag "i")"#
            )
            .unwrap(),
            vec![r#""ABC""#.to_owned(), r#""abc""#.to_owned()]
        );
        // An invalid regex is an unusable path, not a document error.
        assert_eq!(
            path_query(r#"["x"]"#, r#"$[*] ? (@ like_regex "[")"#),
            Err(PathQueryError::UnusablePath)
        );
        // Item methods `.type()` and `.size()`.
        assert_eq!(
            path_query(r#"{"a":1}"#, "$.type()").unwrap(),
            vec![r#""object""#.to_owned()]
        );
        assert_eq!(
            path_query("[1,2,3]", "$.size()").unwrap(),
            vec!["3".to_owned()]
        );
        // `.size()` of a non-array is 1; `.type()` inside a filter selects by type.
        assert_eq!(path_query("5", "$.size()").unwrap(), vec!["1".to_owned()]);
        assert_eq!(
            path_query(r#"[1,"x",true]"#, r#"$[*] ? (@.type() == "string")"#).unwrap(),
            vec![r#""x""#.to_owned()]
        );
        // An unknown item method is an unusable path.
        assert_eq!(
            path_query(r#"{"a":1}"#, "$.nope()"),
            Err(PathQueryError::UnusablePath)
        );
        // A malformed filter is an unusable path, not a document error.
        assert_eq!(
            path_query("[1,2,3]", "$[*] ? (@ >)"),
            Err(PathQueryError::UnusablePath)
        );
    }

    #[test]
    fn path_query_recursive_descent_matches_the_reference_engine() {
        // `.**` yields the value and every descendant in pre-order, then a further step maps each.
        assert_eq!(
            path_query(r#"{"a":{"x":1},"b":{"x":2}}"#, "$.**.x").unwrap(),
            vec!["1".to_owned(), "2".to_owned()]
        );
        assert_eq!(
            path_query(r#"{"a":{"b":{"c":9}}}"#, "$.**.c").unwrap(),
            vec!["9".to_owned()]
        );
        // A bare `$.**` over nested arrays: self first, then each element depth-first.
        assert_eq!(
            path_query("[1,[2,[3]]]", "$.**").unwrap(),
            vec![
                "[1,[2,[3]]]".to_owned(),
                "1".to_owned(),
                "[2,[3]]".to_owned(),
                "2".to_owned(),
                "[3]".to_owned(),
                "3".to_owned(),
            ]
        );
        // Recursive descent as a filter accessor, keeping the matching descendant.
        assert_eq!(
            path_query(r#"{"a":{"x":5},"b":{"x":9}}"#, "$.** ? (@.x == 5)").unwrap(),
            vec![r#"{"x":5}"#.to_owned()]
        );
        // Recursive descent inside an @@ predicate path.
        assert_eq!(
            path_match(r#"{"a":{"x":5}}"#, "$.**.x == 5"),
            Ok(Some(true))
        );
        // The level-bounded `.**{n}` form is not supported and is a loud unusable-path error.
        assert_eq!(
            path_query(r#"{"a":1}"#, "$.**{1}"),
            Err(PathQueryError::UnusablePath)
        );
    }

    #[test]
    fn path_match_predicate_checks_match_the_reference_engine() {
        // A comparison predicate evaluates to its boolean result.
        assert_eq!(path_match(r#"{"a":1}"#, "$.a == 1"), Ok(Some(true)));
        assert_eq!(path_match(r#"{"a":5}"#, "$.a > 3"), Ok(Some(true)));
        // exists(...) and an existential comparison over a wildcard.
        assert_eq!(path_match(r#"{"a":1}"#, "exists($.a)"), Ok(Some(true)));
        assert_eq!(path_match(r#"{"a":[1,2,3]}"#, "$.a[*] > 2"), Ok(Some(true)));
        // A missing path makes the comparison definitely false (not unknown), so NOT of it is true.
        assert_eq!(path_match(r#"{"a":1}"#, "$.x == 1"), Ok(Some(false)));
        assert_eq!(path_match(r#"{"a":1}"#, "!($.x == 1)"), Ok(Some(true)));
        // A type mismatch is a suppressed error → unknown (NULL), not false.
        assert_eq!(path_match(r#"{"a":1}"#, r#"$.a == "s""#), Ok(None));
        assert_eq!(path_match(r#"{"a":1}"#, r#"$.a < "s""#), Ok(None));
        // Existential precedence: a true wins; otherwise an error (unknown) outranks a false.
        assert_eq!(path_match(r#"[1,"s"]"#, "$[*] == 1"), Ok(Some(true)));
        assert_eq!(path_match(r#"[2,"s"]"#, "$[*] == 1"), Ok(None));
        assert_eq!(path_match("[2,3]", "$[*] == 1"), Ok(Some(false)));
        // Three-valued AND / OR with a missing operand.
        assert_eq!(
            path_match(r#"{"a":1}"#, "$.x == 1 && $.a == 1"),
            Ok(Some(false))
        );
        assert_eq!(
            path_match(r#"{"a":1}"#, "$.x == 1 || $.a == 1"),
            Ok(Some(true))
        );
        // `starts with` as a predicate check: true for a matching prefix, unknown for a non-string.
        assert_eq!(
            path_match(r#"{"a":"hello"}"#, r#"$.a starts with "he""#),
            Ok(Some(true))
        );
        assert_eq!(
            path_match(r#"{"a":123}"#, r#"$.a starts with "he""#),
            Ok(None)
        );
        // `like_regex` predicate check, including a case-insensitive flag and a non-string → NULL.
        assert_eq!(
            path_match(r#"{"a":"Hello"}"#, r#"$.a like_regex "^h" flag "i""#),
            Ok(Some(true))
        );
        assert_eq!(path_match(r#"{"a":5}"#, r#"$.a like_regex "5""#), Ok(None));
        // The default flavor does not let `.` match a newline; the `s` flag turns it on. The document
        // is the JSON string "a\nb" (a backslash-n escape, i.e. a real newline in the value).
        assert_eq!(
            path_match(r#""a\nb""#, r#"$ like_regex "a.b""#),
            Ok(Some(false))
        );
        assert_eq!(
            path_match(r#""a\nb""#, r#"$ like_regex "a.b" flag "s""#),
            Ok(Some(true))
        );
        // A bare accessor path is a boolean check only when it is a single boolean value.
        assert_eq!(path_match(r#"{"a":true}"#, "$.a"), Ok(Some(true)));
        assert_eq!(path_match(r#"{"a":1}"#, "$.a"), Ok(None));
        assert_eq!(path_match("[true,false]", "$[*]"), Ok(None));
        // A malformed document is a document error, not a path error.
        assert_eq!(
            path_match("not json", "$.a == 1"),
            Err(PathQueryError::MalformedDocument)
        );
    }

    #[test]
    fn concat_merges_objects_and_joins_everything_else_as_arrays() {
        // Two objects merge shallowly; the right operand wins a shared key, and an object-valued
        // key is replaced rather than merged into.
        assert_eq!(
            concat(r#"{"a":1,"b":2}"#, r#"{"b":3,"c":4}"#).unwrap(),
            r#"{"a":1,"b":3,"c":4}"#
        );
        assert_eq!(
            concat(r#"{"a":{"x":1}}"#, r#"{"a":{"y":2}}"#).unwrap(),
            r#"{"a":{"y":2}}"#
        );
        // Two arrays concatenate; a non-array operand joins as one element, on either side.
        assert_eq!(concat("[1,2]", "[3,4]").unwrap(), "[1,2,3,4]");
        assert_eq!(concat("[1,2]", "3").unwrap(), "[1,2,3]");
        assert_eq!(concat("3", "[1,2]").unwrap(), "[3,1,2]");
        assert_eq!(concat("[1,2]", "null").unwrap(), "[1,2,null]");
        // Neither side an array (including an object beside a scalar): the pair becomes an array.
        assert_eq!(concat("1", "2").unwrap(), "[1,2]");
        assert_eq!(concat("null", "null").unwrap(), "[null,null]");
        assert_eq!(concat(r#"{"a":1}"#, r#""x""#).unwrap(), r#"[{"a":1},"x"]"#);
        // An object beside an array is wrapped, not merged.
        assert_eq!(concat(r#"{"a":1}"#, "[1,2]").unwrap(), r#"[{"a":1},1,2]"#);
        assert_eq!(concat(r#"{"a":1}"#, "[]").unwrap(), r#"[{"a":1}]"#);
        assert_eq!(concat("[]", r#"{"a":1}"#).unwrap(), r#"[{"a":1}]"#);
        // Empty operands of the same shape stay that shape.
        assert_eq!(concat("[]", "[]").unwrap(), "[]");
        assert_eq!(concat("{}", "{}").unwrap(), "{}");
        // Invalid JSON on either side → None.
        assert!(concat("oops", "[]").is_none());
        assert!(concat("[]", "oops").is_none());
    }

    #[test]
    fn delete_removes_keys_elements_and_indices() {
        // Object: by key name; an absent key is a no-op, not an error.
        assert_eq!(
            delete_keys(r#"{"a":1,"b":2}"#, &["a"]).unwrap().unwrap(),
            r#"{"b":2}"#
        );
        assert_eq!(
            delete_keys(r#"{"a":1,"b":2}"#, &["zz"]).unwrap().unwrap(),
            r#"{"a":1,"b":2}"#
        );
        // Several keys at once.
        assert_eq!(
            delete_keys(r#"{"a":1,"b":2,"c":3}"#, &["a", "c"])
                .unwrap()
                .unwrap(),
            r#"{"b":2}"#
        );
        // Array: a key removes *every* equal string element; non-string elements never match.
        assert_eq!(
            delete_keys(r#"["a","b","a"]"#, &["a"]).unwrap().unwrap(),
            r#"["b"]"#
        );
        assert_eq!(delete_keys("[1,2,3]", &["1"]).unwrap().unwrap(), "[1,2,3]");
        // Index: positive, negative (from the end), and out of range (a no-op).
        assert_eq!(delete_index("[1,2,3]", 1).unwrap().unwrap(), "[1,3]");
        assert_eq!(delete_index("[1,2,3]", -1).unwrap().unwrap(), "[1,2]");
        assert_eq!(delete_index("[1,2,3]", 9).unwrap().unwrap(), "[1,2,3]");
        assert_eq!(
            delete_index("[1,2,3]", i64::MIN).unwrap().unwrap(),
            "[1,2,3]"
        );
        // Shapes with nothing to delete are refused, not silently unchanged.
        assert_eq!(delete_keys("1", &["a"]), Err(DeleteRefusal::Scalar));
        assert_eq!(delete_keys(r#""s""#, &["a"]), Err(DeleteRefusal::Scalar));
        assert_eq!(delete_index("1", 0), Err(DeleteRefusal::Scalar));
        assert_eq!(
            delete_index(r#"{"a":1}"#, 0),
            Err(DeleteRefusal::ObjectIndex)
        );
        // Invalid JSON → Ok(None), the same "not a document" signal the other helpers give.
        assert_eq!(delete_keys("oops", &["a"]), Ok(None));
        assert_eq!(delete_index("oops", 0), Ok(None));
    }

    #[test]
    fn delete_path_removes_the_element_at_a_path() {
        let del = |j: &str, p: &[&str]| delete_path(j, p).unwrap().unwrap();
        // Object key, top-level and nested.
        assert_eq!(del(r#"{"a":1,"b":2}"#, &["a"]), r#"{"b":2}"#);
        assert_eq!(
            del(r#"{"a":{"b":1,"c":2}}"#, &["a", "b"]),
            r#"{"a":{"c":2}}"#
        );
        // Array index: positive, negative (from the end).
        assert_eq!(del("[10,20,30]", &["1"]), "[10,30]");
        assert_eq!(del("[10,20,30]", &["-1"]), "[10,20]");
        // Array nested inside an object.
        assert_eq!(del(r#"{"a":[1,2,3]}"#, &["a", "0"]), r#"{"a":[2,3]}"#);
        // Deep mix of object and array steps.
        assert_eq!(
            del(r#"{"a":{"b":{"c":[1,2,3]}}}"#, &["a", "b", "c", "1"]),
            r#"{"a":{"b":{"c":[1,3]}}}"#
        );
        // A missing object key leaves the document unchanged (not an error).
        assert_eq!(del(r#"{"a":1}"#, &["x"]), r#"{"a":1}"#);
        assert_eq!(del(r#"{"a":{"b":1}}"#, &["a", "x"]), r#"{"a":{"b":1}}"#);
        // An out-of-range array index (positive or negative) leaves it unchanged.
        assert_eq!(del("[10,20,30]", &["5"]), "[10,20,30]");
        assert_eq!(del("[10,20,30]", &["-5"]), "[10,20,30]");
        // A single-element path down to the last array element.
        assert_eq!(del("[100]", &["0"]), "[]");
        // An empty path leaves the document unchanged (still canonicalized).
        assert_eq!(del(r#"{ "a": 1 }"#, &[]), r#"{"a":1}"#);
        // An object key is matched as text even when it looks numeric (object, not array, parent).
        assert_eq!(del(r#"{"1":10,"2":20}"#, &["1"]), r#"{"2":20}"#);
        // Navigating *into* a scalar mid-path stops there, leaving the document unchanged.
        assert_eq!(del(r#"{"a":5}"#, &["a", "b"]), r#"{"a":5}"#);
        assert_eq!(
            del(r#"{"a":{"b":5}}"#, &["a", "b", "c"]),
            r#"{"a":{"b":5}}"#
        );
    }

    #[test]
    fn delete_path_reports_scalar_root_and_non_integer_index() {
        // A scalar top-level document with a non-empty path is an error, not a no-op.
        assert_eq!(delete_path("5", &["a"]), Err(DeletePathError::ScalarRoot));
        assert_eq!(
            delete_path(r#""hi""#, &["a"]),
            Err(DeletePathError::ScalarRoot)
        );
        assert_eq!(
            delete_path("null", &["a"]),
            Err(DeletePathError::ScalarRoot)
        );
        // But an *empty* path over a scalar is fine — nothing to follow — and returns it unchanged.
        assert_eq!(delete_path("5", &[]).unwrap().unwrap(), "5");
        // A non-integer element addressing an array is an error, carrying its 1-based position.
        assert_eq!(
            delete_path("[1,2,3]", &["a"]),
            Err(DeletePathError::NonIntegerArrayIndex {
                position: 1,
                element: "a".to_owned(),
            })
        );
        assert_eq!(
            delete_path(r#"{"a":[1,2,3]}"#, &["a", "x", "y"]),
            Err(DeletePathError::NonIntegerArrayIndex {
                position: 2,
                element: "x".to_owned(),
            })
        );
        // The integer check fires before any range check (a non-integer that would be out of range
        // still errors rather than being a silent no-op).
        assert_eq!(
            delete_path("[1,2,3]", &["1.5"]),
            Err(DeletePathError::NonIntegerArrayIndex {
                position: 1,
                element: "1.5".to_owned(),
            })
        );
        // Invalid JSON → Ok(None), the "not a document" signal the sibling helpers give.
        assert_eq!(delete_path("oops", &["a"]), Ok(None));
    }

    #[test]
    fn key_existence_covers_objects_arrays_and_scalar_strings() {
        let obj = r#"{"a":1,"b":2}"#;
        assert!(has_key(obj, "a"));
        assert!(!has_key(obj, "z"));
        // A JSON null value still counts as a present key.
        assert!(has_key(r#"{"a":null}"#, "a"));
        // Arrays match string elements only — a numeric element is not the text key `1`.
        assert!(has_key(r#"["a","b"]"#, "a"));
        assert!(!has_key("[1,2]", "1"));
        // A scalar string matches itself; other scalars have no keys.
        assert!(has_key(r#""a""#, "a"));
        assert!(!has_key("1", "1"));
        assert!(!has_key("oops", "a"));
        // Any / all, with the empty-list identities.
        assert!(has_any_key(obj, &["z", "b"]));
        assert!(!has_any_key(obj, &["z"]));
        assert!(!has_any_key(obj, &[]));
        assert!(has_all_keys(obj, &["a", "b"]));
        assert!(!has_all_keys(obj, &["a", "z"]));
        assert!(has_all_keys(obj, &[]));
    }

    #[test]
    fn numbers_keep_every_digit_and_normalize_the_exponent_form() {
        // The exponent form expands, and a scale written in the source is kept — both the canonical
        // decimal the reference engine prints. Neither goes through `f64`.
        assert_eq!(canonicalize(r#"{"b":1e3}"#).unwrap(), r#"{"b":1000}"#);
        assert_eq!(canonicalize(r#"{"b":1E3}"#).unwrap(), r#"{"b":1000}"#);
        assert_eq!(canonicalize(r#"{"b":1.5e-2}"#).unwrap(), r#"{"b":0.015}"#);
        assert_eq!(canonicalize(r#"{"a":1.0}"#).unwrap(), r#"{"a":1.0}"#);
        assert_eq!(canonicalize(r#"{"c":1}"#).unwrap(), r#"{"c":1}"#);
        assert_eq!(canonicalize(r#"{"n":-2.50}"#).unwrap(), r#"{"n":-2.50}"#);
        // A decimal well past `f64`'s 17 significant digits survives intact — this is the silent
        // truncation the old `f64` round trip caused.
        let long = "0.12345678901234567890123456789";
        assert_eq!(
            canonicalize(&format!(r#"{{"d":{long}}}"#)).unwrap(),
            format!(r#"{{"d":{long}}}"#)
        );
        // Nested positions are normalized too, not just top-level members.
        assert_eq!(
            canonicalize(r#"{"a":[1e2,{"b":2e1}]}"#).unwrap(),
            r#"{"a":[100,{"b":20}]}"#
        );
    }

    #[test]
    fn each_walks_object_members_in_canonical_order() {
        // Members come back in canonical (sorted) key order, values as canonical JSON text.
        assert_eq!(
            each(r#"{"b":2,"a":1}"#).unwrap(),
            vec![
                ("a".to_owned(), "1".to_owned()),
                ("b".to_owned(), "2".to_owned())
            ]
        );
        assert_eq!(each("{}").unwrap(), Vec::<(String, String)>::new());
        // The text form unwraps a string member and turns a JSON null into SQL NULL; anything else
        // keeps its JSON rendering.
        assert_eq!(
            each_text(r#"{"a":"x","b":1,"c":null,"d":[1,2],"e":{"k":1}}"#).unwrap(),
            vec![
                ("a".to_owned(), Some("x".to_owned())),
                ("b".to_owned(), Some("1".to_owned())),
                ("c".to_owned(), None),
                ("d".to_owned(), Some("[1,2]".to_owned())),
                ("e".to_owned(), Some(r#"{"k":1}"#.to_owned())),
            ]
        );
        // A document that is not an object has no members — the caller reports that, so `None`
        // rather than an empty list.
        assert!(each("[1,2]").is_none());
        assert!(each("1").is_none());
        assert!(each("oops").is_none());
        assert!(each_text("[1,2]").is_none());
    }

    #[test]
    fn has_unique_keys_recursive_detects_duplicates_at_every_depth() {
        // No duplicates anywhere → unique.
        assert_eq!(has_unique_keys_recursive(r#"{"a":1,"b":2}"#), Some(true));
        // A top-level duplicate key.
        assert_eq!(has_unique_keys_recursive(r#"{"a":1,"a":2}"#), Some(false));
        // A duplicate NESTED inside a value object — the check is recursive.
        assert_eq!(
            has_unique_keys_recursive(r#"{"a":{"b":1,"b":2}}"#),
            Some(false)
        );
        // A duplicate inside an object that is an array element.
        assert_eq!(
            has_unique_keys_recursive(r#"[{"a":1},{"c":1,"c":2}]"#),
            Some(false)
        );
        // A non-object (array / scalar) is trivially unique.
        assert_eq!(has_unique_keys_recursive("[1,2]"), Some(true));
        assert_eq!(has_unique_keys_recursive("5"), Some(true));
        assert_eq!(has_unique_keys_recursive(r#""s""#), Some(true));
        // Duplicate keys collapse under serde parsing, so a canonical form cannot be used here —
        // but the raw scanner still sees them.
        assert!(canonicalize(r#"{"a":1,"a":2}"#).is_some());
        // Keys that merely share a prefix are distinct.
        assert_eq!(has_unique_keys_recursive(r#"{"a":1,"ab":2}"#), Some(true));
        // A key containing an escaped quote does not end the key early or false-match.
        assert_eq!(
            has_unique_keys_recursive(r#"{"a\"b":1,"a\"b":2}"#),
            Some(false)
        );
        // Invalid JSON → None (the "not a document" signal).
        assert_eq!(has_unique_keys_recursive("not json"), None);
        assert_eq!(has_unique_keys_recursive(r#"{"a":1,}"#), None);
        assert_eq!(has_unique_keys_recursive("{"), None);
    }

    #[test]
    fn objects_render_in_reference_jsonb_key_order() {
        // Keys sort by (length, then bytes): the single-char keys first (bytewise b<c), then the
        // two-char (aa<bb), then the three-char — captured from the reference engine's jsonb.
        assert_eq!(
            canonicalize(r#"{"b":1,"aa":2,"zzz":3,"c":4,"bb":5}"#).unwrap(),
            r#"{"b":1,"c":4,"aa":2,"bb":5,"zzz":3}"#
        );
        // The doc's example: `b` (length 1) precedes `aa` (length 2), which pure bytewise reverses.
        assert_eq!(
            canonicalize(r#"{"b":1,"aa":2}"#).unwrap(),
            r#"{"b":1,"aa":2}"#
        );
        // The order reaches every object render, nested ones included.
        assert_eq!(
            canonicalize(r#"{"outer":{"bb":1,"a":2}}"#).unwrap(),
            r#"{"outer":{"a":2,"bb":1}}"#
        );
        // `object_keys` and `each` report the same order.
        assert_eq!(
            object_keys(r#"{"b":1,"aa":2,"zzz":3}"#).unwrap(),
            vec!["b".to_owned(), "aa".to_owned(), "zzz".to_owned()]
        );
        assert_eq!(
            each(r#"{"aa":1,"b":2}"#).unwrap(),
            vec![
                ("b".to_owned(), "2".to_owned()),
                ("aa".to_owned(), "1".to_owned())
            ]
        );
    }

    #[test]
    fn value_to_json_temporal_uses_iso_8601() {
        use crate::ast::Value as V;
        let ts = crate::temporal::parse_timestamp("2020-01-02 03:04:05").unwrap();
        // A timestamp gets a `T` separator and no zone; a timestamptz gets `T` and `+00:00`.
        assert_eq!(
            to_text(&value_to_json(&V::Timestamp(ts))),
            r#""2020-01-02T03:04:05""#
        );
        assert_eq!(
            to_text(&value_to_json(&V::TimestampTz(ts))),
            r#""2020-01-02T03:04:05+00:00""#
        );
        // Date and time keep their plain ISO forms.
        let d = crate::temporal::parse_date("2020-01-02").unwrap();
        assert_eq!(to_text(&value_to_json(&V::Date(d))), r#""2020-01-02""#);
    }

    #[test]
    fn value_to_json_float_matches_reference() {
        use crate::ast::Value as V;
        let j = |f: f64| to_text(&value_to_json(&V::Float(f)));
        // An integral float loses its `.0`; other finite floats use the shortest decimal.
        assert_eq!(j(1.0), "1");
        assert_eq!(j(100.0), "100");
        assert_eq!(j(1.5), "1.5");
        assert_eq!(j(0.1), "0.1");
        assert_eq!(j(-2.5), "-2.5");
        // Large / small magnitudes expand without an exponent, like the reference.
        assert_eq!(j(1e20), "100000000000000000000");
        assert_eq!(j(1e-7), "0.0000001");
        // Non-finite floats become JSON strings.
        assert_eq!(j(f64::INFINITY), r#""Infinity""#);
        assert_eq!(j(f64::NEG_INFINITY), r#""-Infinity""#);
        assert_eq!(j(f64::NAN), r#""NaN""#);
    }

    #[test]
    fn pretty_matches_reference_layout() {
        // 4-space indent, space after colon, jsonb key order, two-line empty containers.
        assert_eq!(
            pretty(r#"{"b":1,"aa":{"x":[1,2,3],"y":{}},"z":[]}"#).unwrap(),
            "{\n    \"b\": 1,\n    \"z\": [\n    ],\n    \"aa\": {\n        \"x\": [\n            1,\n            2,\n            3\n        ],\n        \"y\": {\n        }\n    }\n}"
        );
        // Empty containers spread over two lines.
        assert_eq!(pretty("{}").unwrap(), "{\n}");
        assert_eq!(pretty("[]").unwrap(), "[\n]");
        // A top-level scalar stays on one line.
        assert_eq!(pretty("42").unwrap(), "42");
        assert_eq!(pretty(r#""hi""#).unwrap(), r#""hi""#);
        assert_eq!(pretty("null").unwrap(), "null");
    }

    #[test]
    fn get_path_navigates_objects_and_arrays() {
        let doc = r#"{"a":{"b":42},"arr":[10,20,30]}"#;
        // Object path.
        assert_eq!(get_path(doc, &["a", "b"]).unwrap(), "42");
        // Array index (as text), then text form.
        assert_eq!(get_path(doc, &["arr", "1"]).unwrap(), "20");
        // Missing key -> None.
        assert!(get_path(doc, &["a", "z"]).is_none());
        // String leaf via #>> yields the raw (unquoted) text.
        let doc2 = r#"{"a":{"b":"hi"}}"#;
        assert_eq!(get_path_text(doc2, &["a", "b"]).unwrap(), "hi");
        // Negative array index counts from the end.
        assert_eq!(get_path(doc, &["arr", "-1"]).unwrap(), "30");
    }
}
