//! Composite (row) types — the value a `CREATE TYPE name AS (a int, b text)` column holds.
//!
//! A composite value is a fixed sequence of fields, each either a value or `NULL`. Its canonical
//! text form is `(f1,f2,…)`: a `NULL` field is written as nothing at all, an empty string as `""`,
//! and any field containing a comma, parenthesis, quote, backslash, or whitespace is quoted with
//! `"` and `\` doubled inside.
//!
//! Note that a composite compares differently from the `ROW(…)` comparison the analyzer desugars:
//! `ROW(1,NULL) = ROW(1,NULL)` is `NULL` (SQL row-value comparison is three-valued), while two
//! composite *values* with `NULL` in the same field are equal. [`CompositeVal::compare`] implements
//! the composite rule; the three-valued form stays in the row-comparison desugaring.
//!
//! A field may itself be of a composite type ([`FieldType::Composite`]). Such a field holds the
//! nested value's own canonical text form, which the outer form quotes like any other text, so
//! `outer_t` with one field `y inner_t` reads and writes as `("(1)")`.

use nusadb_core::engine::ColumnType;

use crate::ast;
use crate::executor::eval::compare as compare_scalar;

/// The declared type of one field of a composite type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldType {
    /// A built-in type.
    Scalar(ColumnType),
    /// Another composite type. The nested value is carried as its canonical text form.
    Composite {
        /// The nested composite type's name.
        name: String,
        /// The nested type's fields, as `(name, type)` in declared order.
        fields: Vec<(String, Self)>,
    },
}

impl FieldType {
    /// The type a value of this field has as an expression: the scalar type itself, or `TEXT` for a
    /// nested composite (carried as its canonical text form).
    #[must_use]
    pub const fn column_type(&self) -> ColumnType {
        match self {
            Self::Scalar(ty) => *ty,
            Self::Composite { .. } => ColumnType::Text,
        }
    }

    /// The nested type's fields when this field is itself composite.
    #[must_use]
    pub fn nested_fields(&self) -> Option<&[(String, Self)]> {
        match self {
            Self::Scalar(_) => None,
            Self::Composite { fields, .. } => Some(fields),
        }
    }
}

impl From<ColumnType> for FieldType {
    fn from(ty: ColumnType) -> Self {
        Self::Scalar(ty)
    }
}

/// The types of a composite's fields, without their names.
#[must_use]
pub fn field_types(fields: &[(String, FieldType)]) -> Vec<FieldType> {
    fields.iter().map(|(_, ty)| ty.clone()).collect()
}

/// A composite value: one entry per field of its type, in declaration order. A field that is SQL
/// `NULL` is [`ast::Value::Null`].
#[derive(Clone, Debug, PartialEq)]
pub struct CompositeVal {
    /// The field values, in the declared order of the composite type.
    pub fields: Vec<ast::Value>,
}

impl CompositeVal {
    /// Wrap field values as a composite.
    #[must_use]
    pub const fn new(fields: Vec<ast::Value>) -> Self {
        Self { fields }
    }

    /// Canonical text form: `(f1,f2,…)`, with a `NULL` field written as nothing and a `json` field
    /// as the `jsonb` value it spells ([`crate::json_text::value_text`]).
    #[must_use]
    pub fn format(&self) -> String {
        let mut out = String::with_capacity(self.text_len());
        out.push('(');
        for (i, f) in self.fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            match f {
                ast::Value::Null => {},
                ast::Value::Text(s) => push_field(&mut out, s),
                ast::Value::JsonText(s) => push_field(&mut out, &crate::json_text::value_text(s)),
                other => push_field(&mut out, &crate::display::value_text(other)),
            }
        }
        out.push(')');
        out
    }

    /// [`format`](Self::format), or `None` when the text would be longer than `max` bytes: its
    /// length is worked out before any of it is made. Each nesting level quotes the level inside
    /// it, which can double its length, so a value built by nesting itself grows quickly.
    #[must_use]
    pub fn format_within(&self, max: usize) -> Option<String> {
        (self.text_len() <= max).then(|| self.format())
    }

    /// The length of the canonical text form, in bytes.
    fn text_len(&self) -> usize {
        let fields = self.fields.iter().map(|f| match f {
            ast::Value::Null => 0,
            ast::Value::Text(s) => field_len(s),
            ast::Value::JsonText(s) => field_len(&crate::json_text::value_text(s)),
            other => field_len(&crate::display::value_text(other)),
        });
        fields.fold(
            self.fields.len().saturating_sub(1) + 2,
            usize::saturating_add,
        )
    }

    /// Order two composites field by field.
    ///
    /// A `NULL` field sorts after every value and equal to another `NULL`, so this is a total order
    /// rather than the three-valued `ROW(…)` comparison. Two composites of different arity compare
    /// by their common prefix and then by field count — the caller is responsible for them being of
    /// the same type, exactly as the range predicates are responsible for a matching element kind.
    #[must_use]
    pub fn compare(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        for (a, b) in self.fields.iter().zip(&other.fields) {
            let ord = match (matches!(a, ast::Value::Null), matches!(b, ast::Value::Null)) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater, // a NULL field sorts last
                (false, true) => Ordering::Less,
                (false, false) => compare_scalar(a, b),
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        self.fields.len().cmp(&other.fields.len())
    }

    /// [`compare`](Self::compare), with a nested composite field ordered by its own fields rather
    /// than by its text form (which would put `(10)` before `(9)`). `types` are the field types of
    /// both values; a nested value that does not parse falls back to its text order.
    #[must_use]
    pub fn compare_typed(&self, other: &Self, types: &[FieldType]) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        for (i, (a, b)) in self.fields.iter().zip(&other.fields).enumerate() {
            let ord = match (a, b) {
                (ast::Value::Null, ast::Value::Null) => Ordering::Equal,
                (ast::Value::Null, _) => Ordering::Greater,
                (_, ast::Value::Null) => Ordering::Less,
                (ast::Value::Text(x), ast::Value::Text(y)) => types
                    .get(i)
                    .and_then(FieldType::nested_fields)
                    .map(field_types)
                    .and_then(|nested| {
                        let (xv, yv) = (parse(x, &nested)?, parse(y, &nested)?);
                        Some(xv.compare_typed(&yv, &nested))
                    })
                    .unwrap_or_else(|| compare_scalar(a, b)),
                _ => compare_scalar(a, b),
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        self.fields.len().cmp(&other.fields.len())
    }
}

/// The largest size limit of one value a statement makes (1 GiB); the server may set a smaller
/// one.
pub const MAX_TEXT: usize = (1 << 30) - 1;

/// Whether a field's text is written quoted: when any of its characters would otherwise be read as
/// composite punctuation, and when it is empty (bare emptiness is how the text form spells `NULL`).
fn needs_quotes(s: &str) -> bool {
    s.is_empty()
        || s.chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\\' | '(' | ')' | ','))
}

/// The length of a field's text as [`push_field`] writes it.
fn field_len(s: &str) -> usize {
    if needs_quotes(s) {
        s.len() + 2 + s.bytes().filter(|b| matches!(b, b'"' | b'\\')).count()
    } else {
        s.len()
    }
}

/// Append a field's text, quoted when it needs to be, with `"` and `\` doubled inside.
fn push_field(out: &mut String, s: &str) {
    if !needs_quotes(s) {
        out.push_str(s);
        return;
    }
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push(c); // doubled, not backslash-escaped
        }
        out.push(c);
    }
    out.push('"');
}

/// Parse the canonical text form of a composite whose fields have the given types.
///
/// Returns `None` if the text is malformed or a field does not parse as its type, and if the field
/// count does not match `field_types` — a composite is a fixed shape, so a short or long literal is
/// a real error rather than something to pad or truncate.
#[must_use]
pub fn parse(s: &str, field_types: &[FieldType]) -> Option<CompositeVal> {
    let t = s.trim();
    let body = t.strip_prefix('(')?.strip_suffix(')')?;
    let raw = split_fields(body)?;
    if raw.len() != field_types.len() {
        return None;
    }
    let mut fields = Vec::with_capacity(raw.len());
    for (text, ty) in raw.iter().zip(field_types) {
        fields.push(match text {
            // An unquoted empty field is NULL; a quoted one is the empty string.
            None => ast::Value::Null,
            Some(v) => parse_field(v, ty)?,
        });
    }
    Some(CompositeVal { fields })
}

/// Split a composite body into its fields, honouring quotes. Each field is `None` when it was
/// written bare-empty (SQL `NULL`) and `Some(text)` otherwise, with quoting already undone.
///
/// A backslash takes the next character literally, inside quotes or out; `""` inside quotes is a
/// literal quote; and a `"` otherwise opens or closes a quoted section, which may sit next to bare
/// text in the same field. Whitespace is never trimmed — a field of one space is that space, not
/// `NULL`.
fn split_fields(body: &str) -> Option<Vec<Option<String>>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut was_quoted) = (false, false);
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // An escape takes the next character as itself; a trailing one escapes nothing.
            '\\' => cur.push(chars.next()?),
            '"' if quoted => {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    quoted = false;
                }
            },
            '"' => {
                quoted = true;
                was_quoted = true;
            },
            ',' if !quoted => {
                out.push((was_quoted || !cur.is_empty()).then(|| std::mem::take(&mut cur)));
                cur.clear();
                was_quoted = false;
            },
            _ => cur.push(c),
        }
    }
    if quoted {
        return None; // an unterminated quoted field
    }
    out.push((was_quoted || !cur.is_empty()).then_some(cur));
    Some(out)
}

/// Parse one field's text as `ty`. A nested composite field is parsed against its own fields and
/// kept as its canonical text form; a built-in type takes the same text input its cast accepts.
fn parse_field(s: &str, ty: &FieldType) -> Option<ast::Value> {
    let ty = match ty {
        FieldType::Composite { fields, .. } => {
            return parse(s, &field_types(fields)).map(|v| ast::Value::Text(v.format()));
        },
        FieldType::Scalar(ty) => *ty,
    };
    Some(match ty.physical() {
        // The same boolean spellings a text cast accepts.
        ColumnType::Bool => ast::Value::Bool(match s.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "on" | "1" => true,
            "false" | "f" | "no" | "n" | "off" | "0" => false,
            _ => return None,
        }),
        ColumnType::Int => ast::Value::Int(s.parse().ok()?),
        ColumnType::Float => ast::Value::Float(s.parse().ok()?),
        ColumnType::Text => ast::Value::Text(s.to_owned()),
        ColumnType::Numeric { .. } => ast::Value::Numeric(crate::numeric::Decimal::parse(s)?),
        ColumnType::Date => ast::Value::Date(crate::temporal::parse_date(s)?),
        ColumnType::Time => ast::Value::Time(crate::temporal::parse_time(s)?),
        ColumnType::TimeTz => ast::Value::TimeTz(crate::temporal::parse_timetz(s)?),
        ColumnType::Timestamp => ast::Value::Timestamp(crate::temporal::parse_timestamp(s)?),
        ColumnType::TimestampTz => ast::Value::TimestampTz(crate::temporal::parse_timestamptz_at(
            s,
            crate::executor::statement_tz_offset_secs(),
        )?),
        ColumnType::Uuid => ast::Value::Uuid(crate::temporal::parse_uuid(s)?),
        ColumnType::Macaddr => ast::Value::Macaddr(crate::macaddr::parse(s)?),
        ColumnType::Macaddr8 => ast::Value::Macaddr8(crate::macaddr8::parse(s)?),
        ColumnType::Geometry(kind) => ast::Value::Geometry(crate::geometry::parse(s, kind)?),
        ColumnType::Inet => ast::Value::Inet(crate::inet::parse_inet(s)?),
        ColumnType::Cidr => ast::Value::Inet(crate::inet::parse_cidr(s)?),
        // A `json` field holds the jsonb value it spells, shown as a `json` value, so the
        // composite's canonical text is one for every spelling of the document (see `format`).
        ColumnType::Json => crate::json_text::validate(s)
            .then(|| ast::Value::JsonText(crate::json_text::value_text(s).into_owned()))?,
        ColumnType::Jsonb => ast::Value::Json(crate::json::canonicalize(s)?),
        ColumnType::Tsvector => ast::Value::Tsvector(crate::fts::parse_tsvector(s).ok()?),
        ColumnType::Tsquery => ast::Value::Tsquery(crate::fts::parse_tsquery(s).ok()?),
        ColumnType::Range(kind) => ast::Value::Range(Box::new(crate::range::parse(s, kind)?)),
        // A bit-string field follows the assignment rule, not the padding cast: `BIT(n)` takes
        // exactly n bits and `BIT VARYING(n)` at most n.
        ColumnType::Bit(n) => {
            let bits = crate::bit::parse(s).filter(|b| b.len() == n as usize)?;
            ast::Value::Bit(bits)
        },
        ColumnType::VarBit(max) => {
            let bits =
                crate::bit::parse(s).filter(|b| max.is_none_or(|n| b.len() <= n as usize))?;
            ast::Value::Bit(bits)
        },
        // Every other type (bytea, interval, arrays, ...) takes the text input of its
        // cast, so a field reads exactly what `'text'::type` would.
        _ => crate::executor::eval::cast_value(ast::Value::Text(s.to_owned()), ty).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(n: i64) -> ast::Value {
        ast::Value::Int(n)
    }

    fn text(s: &str) -> ast::Value {
        ast::Value::Text(s.to_owned())
    }

    const T_INT_TEXT: &[FieldType] = &[
        FieldType::Scalar(ColumnType::Int),
        FieldType::Scalar(ColumnType::Text),
    ];

    #[test]
    fn a_nested_value_is_measured_before_it_is_made() {
        // Each level quotes the one inside it, doubling its quotes: the length grows by about two
        // each level, and the limit refuses the first level past it without making it.
        let mut text = CompositeVal::new(vec![ast::Value::Int(1)]).format();
        let mut levels = None;
        for level in 0..20 {
            let nested = CompositeVal::new(vec![ast::Value::Text(text.clone())]);
            let Some(next) = nested.format_within(4096) else {
                assert!(nested.text_len() > 4096);
                levels = Some(level);
                break;
            };
            assert_eq!(next.len(), nested.text_len());
            assert!(next.len() > text.len());
            text = next;
        }
        assert!(levels.is_some_and(|l| (5..20).contains(&l)), "{levels:?}");
        assert_eq!(
            CompositeVal::new(vec![ast::Value::Text(text)])
                .format_within(usize::MAX)
                .map(|t| t.len() > 4096),
            Some(true)
        );
    }

    #[test]
    fn format_writes_null_as_nothing_and_quotes_what_needs_it() {
        let c = |fields: Vec<ast::Value>| CompositeVal::new(fields).format();
        assert_eq!(c(vec![int(1), text("abc")]), "(1,abc)");
        // A NULL field is bare; an empty string is a quoted empty field. The two must not collide.
        assert_eq!(c(vec![int(1), ast::Value::Null]), "(1,)");
        assert_eq!(c(vec![int(1), text("")]), "(1,\"\")");
        assert_eq!(c(vec![ast::Value::Null, ast::Value::Null]), "(,)");
        // Punctuation and whitespace force quoting; `"` and `\` double.
        assert_eq!(c(vec![int(1), text("a b")]), "(1,\"a b\")");
        assert_eq!(c(vec![int(1), text("a,b")]), "(1,\"a,b\")");
        assert_eq!(c(vec![int(1), text("a\"b")]), "(1,\"a\"\"b\")");
        assert_eq!(c(vec![int(1), text("a\\b")]), "(1,\"a\\\\b\")");
        assert_eq!(c(vec![int(1), text("(x)")]), "(1,\"(x)\")");
        assert_eq!(c(vec![int(1), text(" x")]), "(1,\" x\")");
    }

    #[test]
    fn parse_round_trips_the_format_including_null_versus_empty() {
        for fields in [
            vec![int(1), text("abc")],
            vec![int(1), ast::Value::Null],
            vec![int(1), text("")],
            vec![ast::Value::Null, ast::Value::Null],
            vec![int(1), text("a,b")],
            vec![int(1), text("a\"b")],
            vec![int(1), text("a\\b")],
            vec![int(1), text(" x")],
            vec![int(-5), text("(x)")],
        ] {
            let v = CompositeVal::new(fields);
            assert_eq!(
                parse(&v.format(), T_INT_TEXT),
                Some(v.clone()),
                "round-trip changed {}",
                v.format()
            );
        }
        // The distinction the text form turns on: bare-empty is NULL, quoted-empty is "".
        assert_eq!(
            parse("(1,)", T_INT_TEXT),
            Some(CompositeVal::new(vec![int(1), ast::Value::Null]))
        );
        assert_eq!(
            parse("(1,\"\")", T_INT_TEXT),
            Some(CompositeVal::new(vec![int(1), text("")]))
        );
    }

    #[test]
    fn parse_rejects_malformed_and_mis_shaped_literals() {
        for bad in [
            "1,abc",     // no parentheses
            "(1,abc",    // unterminated
            "(1,\"abc)", // unterminated quote
            "(1,abc\\)", // a trailing backslash escapes nothing
            "(1)",       // too few fields
            "(1,abc,2)", // too many fields
            "(x,abc)",   // field does not parse as its type
        ] {
            assert_eq!(parse(bad, T_INT_TEXT), None, "accepted {bad}");
        }
    }

    #[test]
    fn parse_follows_the_escaping_rules_of_the_reference_engine() {
        let b = |s: &str| parse(s, T_INT_TEXT).and_then(|c| c.fields.get(1).cloned());
        // A backslash takes the next character literally — inside quotes or out.
        assert_eq!(b("(1,a\\b)"), Some(text("ab")));
        assert_eq!(b("(1,\"a\\b\")"), Some(text("ab")));
        assert_eq!(b("(1,a\\,b)"), Some(text("a,b")));
        assert_eq!(b("(1,a\\)b)"), Some(text("a)b")));
        // A doubled backslash is one literal backslash — the form `format` writes.
        assert_eq!(b("(1,\"a\\\\b\")"), Some(text("a\\b")));
        // A doubled quote inside quotes is one literal quote, not a close-then-reopen.
        assert_eq!(b("(1,\"a\"\"b\")"), Some(text("a\"b")));
        // A quoted section may sit beside bare text in the same field.
        assert_eq!(b("(1,\"a\"b)"), Some(text("ab")));
        // Whitespace is never trimmed: a lone space is that space, not NULL.
        assert_eq!(b("(1, x)"), Some(text(" x")));
        assert_eq!(b("(1,x )"), Some(text("x ")));
        assert_eq!(b("(1, )"), Some(text(" ")));
    }

    #[test]
    fn fields_of_quoted_types_and_nested_composites_parse() {
        use nusadb_core::engine::ArrayElem;
        let types = [
            FieldType::Scalar(ColumnType::Bytes),
            FieldType::Scalar(ColumnType::Interval),
            FieldType::Scalar(ColumnType::Array(ArrayElem::Int)),
        ];
        let v = parse("(\"\\\\x01\",\"1 day\",\"{1,2}\")", &types).expect("parses");
        assert_eq!(v.fields.first(), Some(&ast::Value::Bytes(vec![1])));
        assert_eq!(parse(&v.format(), &types), Some(v));

        let inner = vec![
            ("x".to_owned(), FieldType::Scalar(ColumnType::Int)),
            ("t".to_owned(), FieldType::Scalar(ColumnType::Text)),
        ];
        let outer = [
            FieldType::Composite {
                name: "inner_t".to_owned(),
                fields: inner,
            },
            FieldType::Scalar(ColumnType::Int),
        ];
        // The nested value is checked against its own fields and kept in canonical form.
        let v = parse("(\"(1, a)\",2)", &outer).expect("parses");
        assert_eq!(v.fields.first(), Some(&text("(1,\" a\")")));
        assert_eq!(parse("(\"(x,a)\",2)", &outer), None);
        assert_eq!(parse("(\"(1)\",2)", &outer), None);
        // A nested field orders by its fields, so 9 sorts before 10.
        let nine = parse("(\"(9,a)\",1)", &outer).expect("parses");
        let ten = parse("(\"(10,a)\",1)", &outer).expect("parses");
        assert_eq!(nine.compare_typed(&ten, &outer), std::cmp::Ordering::Less);
    }

    #[test]
    fn compare_orders_field_by_field_with_nulls_last() {
        use std::cmp::Ordering;
        let v = |a: ast::Value, b: ast::Value| CompositeVal::new(vec![a, b]);
        // Earlier fields dominate.
        assert_eq!(
            v(int(1), text("a")).compare(&v(int(1), text("b"))),
            Ordering::Less
        );
        assert_eq!(
            v(int(1), text("a")).compare(&v(int(2), text("a"))),
            Ordering::Less
        );
        assert_eq!(
            v(int(2), text("a")).compare(&v(int(1), text("b"))),
            Ordering::Greater
        );
        // A NULL field sorts after every value, in any position.
        assert_eq!(
            v(int(1), text("a")).compare(&v(int(1), ast::Value::Null)),
            Ordering::Less
        );
        assert_eq!(
            v(int(1), ast::Value::Null).compare(&v(int(1), text("a"))),
            Ordering::Greater
        );
        assert_eq!(
            v(ast::Value::Null, int(1)).compare(&v(int(1), int(1))),
            Ordering::Greater
        );
        // Two NULLs in the same field are equal — unlike the three-valued `ROW(…)` comparison.
        assert_eq!(
            v(int(1), ast::Value::Null).compare(&v(int(1), ast::Value::Null)),
            Ordering::Equal
        );
    }
}
