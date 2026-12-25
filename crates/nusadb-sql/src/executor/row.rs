//! Tuple codec: schema-aware encoding of a [`Row`] to/from the opaque byte
//! tuples the [`StorageEngine`](nusadb_core::StorageEngine) treaty stores.
//!
//! Per-column layout: one tag byte (`0` = NULL, `1` = present), then if
//! present, the value bytes (little-endian):
//!
//! | [`ColumnType`]      | Bytes after the present-tag                      |
//! |---------------------|---------------------------------------------------|
//! | `Bool`              | 1 byte (`0` / `1`)                                |
//! | `Int` / `Timestamp` | 8 bytes (`i64::to_le_bytes`)                      |
//! | `Float`             | 8 bytes (`f64::to_le_bytes`)                      |
//! | `Text` / `Bytes`    | 4-byte `u32` LE length, then that many raw bytes  |
//!
//! `Bytes` and `Timestamp` columns are catalog-creatable but have no SQL
//! literal syntax to populate them today — the parser only produces
//! `Bool/Int/Float/Text/Null` literals — so non-`NULL` values for those
//! types are rejected here as `Error::TypeMismatch`.

// The `i64 as f64` widening below is the analyzer-sanctioned coercion when
// an integer literal lands in a float column (`check_assignable`).
#![allow(
    clippy::cast_precision_loss,
    reason = "intentional Int->Float widening per analyzer's assignment rule"
)]

use nusadb_core::ColumnType;
use nusadb_core::engine::ArrayElem;

use crate::ast;
use crate::error::Error;

/// A row of values, one entry per column of its source table's schema.
pub type Row = Vec<ast::Value>;

const TAG_NULL: u8 = 0;
const TAG_PRESENT: u8 = 1;
/// An array element that is itself an array (a multidimensional array's sub-array), encoded
/// recursively with the same element type.
const TAG_ARRAY: u8 = 2;

/// The most dimensions an array value may have (the standard engines' limit). Every nested path —
/// text parsing, the constructor, casting, encoding and decoding — is bounded by it, so a hostile
/// `{{{{…}}}}` literal or a corrupt tuple can never recurse the stack out.
pub(crate) const MAX_ARRAY_DIMS: usize = 6;

/// The typed error for an array deeper than [`MAX_ARRAY_DIMS`].
pub(crate) fn array_dims_exceeded(dims: usize) -> Error {
    Error::LimitExceeded(format!(
        "number of array dimensions ({dims}) exceeds the maximum allowed ({MAX_ARRAY_DIMS})"
    ))
}

/// Why an array text literal failed to parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArrayTextError {
    /// Not a well-formed `{...}` literal (unbalanced braces, unterminated quote, stray character).
    Malformed,
    /// Nested deeper than [`MAX_ARRAY_DIMS`] (the offending depth).
    TooDeep(usize),
}

/// Encode `row` into the opaque byte form the storage engine accepts.
///
/// `schema` is the source table's column types in declaration order; `row`
/// must have the same length.
pub(crate) fn encode(row: &[ast::Value], schema: &[ColumnType]) -> Result<Vec<u8>, Error> {
    if row.len() != schema.len() {
        return Err(Error::MalformedBatch {
            context: "tuple encode".to_owned(),
            expected: schema.len(),
            found: row.len(),
        });
    }
    let mut out = Vec::with_capacity(row.len() * 9);
    for (value, ty) in row.iter().zip(schema) {
        if matches!(value, ast::Value::Null) {
            out.push(TAG_NULL);
        } else {
            out.push(TAG_PRESENT);
            encode_value(value, *ty, &mut out)?;
        }
    }
    Ok(out)
}

/// Convert a value that differs from its column's type only by the time-zone facet into the
/// column's own type, in place. Every other value is left untouched.
///
/// `TIMESTAMP` and `TIMESTAMPTZ` are both micros since the epoch and the session time zone is fixed
/// at UTC, so the conversion preserves the instant exactly. Applying it to a row *before* it is
/// written makes the row the DML path hands to `RETURNING` carry the column's declared type, rather
/// than the type the expression happened to produce (`CURRENT_TIMESTAMP` is a `timestamptz`).
///
/// Takes one value at a time so a caller with the column types in any shape — a `ColumnType` slice
/// or a `ColumnDef` list — can drive it without materializing a second one per row.
pub(crate) fn adopt_column_type(value: &mut ast::Value, ty: ColumnType) -> Result<(), Error> {
    use ColumnType as T;
    use ast::Value as V;
    match (&*value, ty.physical()) {
        // A value whose runtime type differs from the column's stored type is coerced to the column
        // type here — before the index key, uniqueness check, RLS, and RETURNING ever see the row —
        // so all of them (and the stored bytes, and a later read) agree. Without this, e.g. an INT
        // written to a NUMERIC column, or a text literal to a TIMESTAMPTZ column, is indexed under a
        // key of the wrong type that a correctly-typed `=` lookup never finds: a silent row-miss
        // through the index, PRIMARY KEY included. The full column type is used, so a NUMERIC is
        // rescaled to the column's scale exactly as storage does.
        // A text written to a JSON / JSONB column becomes the document it spells, so a CHECK
        // comparing it with a JSON value sees a JSON value too.
        // A DATE written to a timestamp column is its midnight; a NUMERIC or FLOAT written to an
        // integer column is rounded and range-checked by the cast, whose error is the write's.
        // So is each other assignment cast between kinds of one family: a timestamp to its date or
        // time of day, a time with or without its zone, a time to an interval and back, an address
        // to a network and back. An integer is range-checked against a `SMALLINT` or `INTEGER`
        // column (`22003`), as the cast does.
        // A `json` value written to a `jsonb` column becomes its canonical form, and a `jsonb` value
        // written to a `json` column the text it shows, as the stored value will read back.
        (V::JsonText(_), T::Json) if ty == T::Jsonb => {
            *value = super::eval::cast_value(value.clone(), ty)?;
        },
        (V::Json(_), T::Json) if ty == T::Json => {
            *value = super::eval::cast_value(value.clone(), ty)?;
        },
        (V::Int(_) | V::Numeric(_) | V::Float(_), T::Int) if ty == T::SmallInt => {
            *value = super::eval::cast_value(value.clone(), ty).map_err(|e| match e {
                Error::IntegerOutOfRange => Error::Coded {
                    message: "smallint out of range".to_owned(),
                    sqlstate: "22003",
                },
                other => other,
            })?;
        },
        // A timestamp with a zone becomes the session zone's wall time and back, as the cast does.
        (V::TimestampTz(_), T::Timestamp)
        | (V::Timestamp(_), T::TimestampTz)
        | (V::Date(_), T::Timestamp | T::TimestampTz)
        | (V::Numeric(_) | V::Float(_), T::Int)
        | (V::Timestamp(_) | V::TimestampTz(_), T::Date)
        | (V::Timestamp(_) | V::TimestampTz(_) | V::TimeTz(_) | V::Interval(_), T::Time)
        | (V::TimestampTz(_) | V::Time(_), T::TimeTz)
        | (V::Time(_), T::Interval)
        | (V::Inet(_), T::Inet | T::Cidr) => {
            *value = super::eval::cast_value(value.clone(), ty)?;
        },
        (V::Int(_), T::Int) if ty == T::Int => {
            *value = super::eval::cast_value(value.clone(), ty)?;
        },
        (V::Int(_) | V::Numeric(_) | V::Float(_) | V::Text(_), T::Numeric { .. })
        | (V::Int(_) | V::Numeric(_) | V::Text(_), T::Float)
        | (
            V::Text(_),
            T::TimestampTz
            | T::Timestamp
            | T::Date
            | T::Time
            | T::TimeTz
            | T::Interval
            | T::Uuid
            | T::Macaddr
            | T::Macaddr8
            | T::Json,
        ) => {
            if let Ok(coerced) = super::eval::cast_value(value.clone(), ty) {
                *value = coerced;
            }
        },
        // A value of any other type written to a text, `VARCHAR` or `CHAR` column is stored as its
        // text form, the one a cast to TEXT gives (an enum value as its label).
        (V::Enum { label, .. }, T::Text) => {
            *value = V::Text(label.clone());
        },
        (v, T::Text) if !matches!(v, V::Text(_) | V::Null) => {
            *value = super::eval::cast_value(value.clone(), T::Text)?;
        },
        _ => {},
    }
    Ok(())
}

/// The element type an array column was declared with, from the name its synthetic check gives it
/// (`smallint`, `integer`, `numeric(p, s)`): the element types narrower than the one an array keeps.
///
/// # Errors
/// Any other name.
pub(crate) fn narrowed_element_type(name: &str) -> Result<ColumnType, Error> {
    match crate::parser::parse_column_type(name)? {
        ty @ (ColumnType::SmallInt | ColumnType::Int) => Ok(ty),
        ty @ ColumnType::Numeric { precision, .. } if precision > 0 => Ok(ty),
        _ => Err(Error::InvalidStatement(format!(
            "nusadb_array_fits() does not narrow array elements to {name}"
        ))),
    }
}

/// Bring every element of the array `value` (nested arrays included) to the element type `elem`
/// it was declared with ([`narrowed_element_type`]), in place. A `NUMERIC(p, s)` element is rounded
/// to scale `s`; an element out of range for its type is an error (`22003`). A non-array value is
/// left alone.
///
/// # Errors
/// An element out of range.
pub(crate) fn fit_array_elements(value: &mut ast::Value, elem: ColumnType) -> Result<(), Error> {
    let ast::Value::Array(items) = value else {
        return Ok(());
    };
    for item in items {
        match item {
            ast::Value::Array(_) => fit_array_elements(item, elem)?,
            ast::Value::Null => {},
            ast::Value::Int(i) => match elem {
                ColumnType::SmallInt if i16::try_from(*i).is_err() => {
                    return Err(Error::Coded {
                        message: "smallint out of range".to_owned(),
                        sqlstate: "22003",
                    });
                },
                ColumnType::Int if i32::try_from(*i).is_err() => {
                    return Err(Error::IntegerOutOfRange);
                },
                ColumnType::Numeric { .. } => {
                    *item = super::eval::cast_value(item.clone(), elem)?;
                },
                _ => {},
            },
            other if matches!(elem, ColumnType::Numeric { .. }) => {
                *other = super::eval::cast_value(other.clone(), elem)?;
            },
            _ => {},
        }
    }
    Ok(())
}

/// Apply a `VARCHAR(n)` / `CHAR(n)` column's declared length to a text value about to be written,
/// in place. Every non-text value and every unbounded/non-character type is left untouched.
///
/// The rule mirrors the reference engine: a string longer than the declared length is an error —
/// *unless* every character past the limit is a space, in which case the excess blanks are truncated
/// and the value stored. `CHAR(n)` is blank-padded (bpchar); its trailing blanks are insignificant,
/// so a value overflowing only by blanks is accepted under the same rule (the encoder then strips the
/// remaining trailing blanks into the canonical form). Length is counted in characters, not bytes.
pub(crate) fn coerce_char_length(value: &mut ast::Value, ty: ColumnType) -> Result<(), Error> {
    let limit = match ty {
        ColumnType::VarChar(n) | ColumnType::Char(n) => n as usize,
        _ => return Ok(()),
    };
    let ast::Value::Text(s) = value else {
        return Ok(());
    };
    // The byte offset of the char just past the limit; `None` means the string is within the limit.
    let Some((cut, _)) = s.char_indices().nth(limit) else {
        return Ok(());
    };
    if s[cut..].bytes().all(|b| b == b' ') {
        // The overflow is all trailing blanks — truncate to the declared length and keep the value.
        s.truncate(cut);
        Ok(())
    } else {
        Err(Error::StringTooLong {
            ty: super::ddl::type_name(ty),
        })
    }
}

/// Resolve a text value assigned to an enum column into a [`Value::Enum`](ast::Value::Enum) carrying
/// its declaration-order ordinal, in place. `labels` is the enum type's ordered label set and
/// `enum_type` its name (for the error message). `NULL` and an already-resolved enum are left as is.
///
/// An unknown label is rejected as `22P02` (`invalid_text_representation`), matching the reference
/// engine's `invalid input value for enum` error.
pub(crate) fn coerce_enum(
    value: &mut ast::Value,
    labels: &[String],
    enum_type: &str,
) -> Result<(), Error> {
    let label = match value {
        ast::Value::Text(s) => std::mem::take(s),
        // Already resolved, or NULL — nothing to do.
        ast::Value::Enum { .. } | ast::Value::Null => return Ok(()),
        other => {
            return Err(Error::Coded {
                message: format!(
                    "invalid input value for enum {enum_type}: {}",
                    crate::display::value_text(other)
                ),
                sqlstate: "22P02",
            });
        },
    };
    match labels.iter().position(|l| *l == label) {
        Some(ordinal) => {
            *value = ast::Value::Enum {
                // An enum has at most a modest number of labels; the position fits a u32.
                ordinal: u32::try_from(ordinal).unwrap_or(u32::MAX),
                label,
            };
            Ok(())
        },
        None => Err(Error::Coded {
            message: format!("invalid input value for enum {enum_type}: \"{label}\""),
            sqlstate: "22P02",
        }),
    }
}

/// The first column of a stored tuple when it is a present text value, read in place without
/// decoding the rest of the row; `None` when it is `NULL` or not a well-formed text value.
pub(crate) fn leading_text(bytes: &[u8]) -> Option<&str> {
    match bytes.first() {
        Some(&TAG_PRESENT) => read_text_field(bytes, 1).ok().map(|(text, _)| text),
        _ => None,
    }
}

/// The first `N` columns of a stored tuple when each is a present text value, as the bytes they are
/// stored as: read in place without checking that they are UTF-8, decoding the rest of the row or
/// copying anything; `None` when one of them is `NULL` or missing. A caller compares them with
/// names it already holds before reading any of them as text with [`leading_texts`].
pub(crate) fn leading_fields<const N: usize>(bytes: &[u8]) -> Option<[&[u8]; N]> {
    let mut out: [&[u8]; N] = [&[]; N];
    let mut pos = 0;
    for slot in &mut out {
        if bytes.get(pos) != Some(&TAG_PRESENT) {
            return None;
        }
        let (field, next) = read_bytes_field(bytes, pos + 1).ok()?;
        *slot = field;
        pos = next;
    }
    Some(out)
}

/// The first `N` columns of a stored tuple when each is a present text value, read in place
/// without decoding the rest of the row or copying the text; `None` when one of them is `NULL`,
/// missing or not a well-formed text value.
pub(crate) fn leading_texts<const N: usize>(bytes: &[u8]) -> Option<[&str; N]> {
    let mut out = [""; N];
    let mut pos = 0;
    for slot in &mut out {
        if bytes.get(pos) != Some(&TAG_PRESENT) {
            return None;
        }
        let (text, next) = read_text_field(bytes, pos + 1).ok()?;
        *slot = text;
        pos = next;
    }
    Some(out)
}

/// Decode a stored tuple back into a [`Row`].
pub(crate) fn decode(bytes: &[u8], schema: &[ColumnType]) -> Result<Row, Error> {
    let mut row = Vec::with_capacity(schema.len());
    let mut pos = 0;
    for &ty in schema {
        let tag = *bytes
            .get(pos)
            .ok_or(Error::MalformedTuple { offset: pos })?;
        pos += 1;
        match tag {
            TAG_NULL => row.push(ast::Value::Null),
            TAG_PRESENT => {
                let (value, next) = decode_value(bytes, pos, ty)?;
                row.push(value);
                pos = next;
            },
            _ => return Err(Error::MalformedTuple { offset: pos - 1 }),
        }
    }
    Ok(row)
}

/// Decode a stored tuple into a *narrowed* [`Row`] holding only the columns in
/// `keep` — the projection-pushdown read path.
///
/// `schema` is the full table's column types in declaration order; `keep` lists
/// the source ordinals to materialize, **ascending**, and the returned row holds
/// exactly those values in that order. The tuple encoding is positional, so the
/// cursor is still advanced past every column, but a dropped column is *skipped*
/// (see [`skip_value`]) rather than decoded — so a dropped blob never allocates
/// the `String`/`Vec` a full decode would build and immediately discard.
pub(crate) fn decode_projected(
    bytes: &[u8],
    schema: &[ColumnType],
    keep: &[usize],
) -> Result<Row, Error> {
    let mut row = Vec::with_capacity(keep.len());
    let mut pos = 0;
    let mut want = keep.iter().peekable();
    for (idx, &ty) in schema.iter().enumerate() {
        let tag = *bytes
            .get(pos)
            .ok_or(Error::MalformedTuple { offset: pos })?;
        pos += 1;
        let wanted = want.peek().is_some_and(|&&w| w == idx);
        match tag {
            TAG_NULL => {
                if wanted {
                    row.push(ast::Value::Null);
                    want.next();
                }
            },
            // Materialize a kept column; for a dropped one, advance the cursor past it **without**
            // building the value (skipping the String/Vec allocation of a discarded blob), landing
            // at exactly the offset a full decode would.
            TAG_PRESENT => {
                if wanted {
                    let (value, next) = decode_value(bytes, pos, ty)?;
                    row.push(value);
                    pos = next;
                    want.next();
                } else {
                    pos = skip_value(bytes, pos, ty)?;
                }
            },
            _ => return Err(Error::MalformedTuple { offset: pos - 1 }),
        }
    }
    Ok(row)
}

/// Advance past one present (`TAG_PRESENT`) stored value of type `ty` at `pos`, returning the next
/// position, **without materializing the value** — the projected-read skip for a dropped column.
///
/// For the heap-allocating length-prefixed blob types (`TEXT`/`VARCHAR`/`CHAR`, `BYTEA`,
/// `JSON`/`JSONB`) it bounds- (and, for text, UTF-8-) validates and advances exactly as
/// [`decode_value`] does, but never owns the discarded `String`/`Vec`. Every other type — stack-only
/// scalars and the structured `ARRAY`/`VECTOR` — delegates to [`decode_value`] and discards the
/// value, which advances the cursor and raises any malformed-tuple error identically to a full
/// decode. So the returned offset (and any error) matches [`decode_value`] for every type.
pub(crate) fn skip_value(bytes: &[u8], pos: usize, ty: ColumnType) -> Result<usize, Error> {
    match ty {
        // TEXT/VARCHAR/CHAR and JSON/JSONB share the `[u32 len][len UTF-8 bytes]` layout;
        // `read_text_field` bounds- and UTF-8-validates and returns the end offset without owning
        // the string (the `.to_owned()` a full decode pays is exactly what a dropped column skips).
        // GEOMETRY shares the length-prefixed canonical-text layout, so it skips the same way (no
        // parse needed to advance the cursor).
        ColumnType::Text
        | ColumnType::VarChar(_)
        | ColumnType::Char(_)
        | ColumnType::Json
        | ColumnType::Jsonb
        | ColumnType::Geometry(_)
        | ColumnType::Tsvector
        | ColumnType::Tsquery
        | ColumnType::Xml => Ok(read_text_field(bytes, pos)?.1),
        // ENUM: a u32 ordinal then a length-prefixed label; skip both (matching `decode_value`).
        ColumnType::Enum => Ok(read_text_field(bytes, pos + 4)?.1),
        // BYTEA: `[u32 len][len raw bytes]`, no UTF-8 validation (matching `decode_value`).
        ColumnType::Bytes => {
            let len = u32::from_le_bytes(read_array::<4>(bytes, pos)?) as usize;
            let start = pos + 4;
            let end = start
                .checked_add(len)
                .ok_or(Error::MalformedTuple { offset: start })?;
            bytes
                .get(start..end)
                .ok_or(Error::MalformedTuple { offset: start })?;
            Ok(end)
        },
        // Stack-only scalars (Bool/Int/Float/temporal/Uuid/Numeric/Interval) allocate nothing, and
        // the structured Array/Vector layout is not a simple length prefix — decode and discard,
        // which advances the cursor identically.
        _ => Ok(decode_value(bytes, pos, ty)?.1),
    }
}

/// Canonical storage form of a `CHAR(n)`/bpchar text value: trailing U+0020 spaces are insignificant
/// and stripped (a trailing tab stays — only spaces pad). Returns `None` (encode the value as-is) for
/// any non-`CHAR` column or non-text value, so `VARCHAR`/`TEXT` keep their trailing blanks.
fn bpchar_canonical(value: &ast::Value, ty: ColumnType) -> Option<ast::Value> {
    match (ty, value) {
        (ColumnType::Char(_), ast::Value::Text(s)) => {
            // Only allocate when there are trailing blanks to strip — the common case (no padding)
            // returns `None` and the original value is encoded in place.
            let trimmed = s.trim_end_matches(' ');
            (trimmed.len() != s.len()).then(|| ast::Value::Text(trimmed.to_owned()))
        },
        _ => None,
    }
}

/// Write `s` length-prefixed (a `u32` little-endian length then the UTF-8 bytes), the same framing
/// as a `TEXT` field. Used for the canonical text form of a `GEOMETRY` value.
fn write_geometry_text(s: &str, out: &mut Vec<u8>) -> Result<(), Error> {
    let len = u32::try_from(s.len())
        .map_err(|_| Error::LimitExceeded("geometry value larger than 4 GiB".to_owned()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-(value, type) encoding dispatch; length tracks the type set"
)]
fn encode_value(value: &ast::Value, ty: ColumnType, out: &mut Vec<u8>) -> Result<(), Error> {
    // A `CHAR(n)`/bpchar value is stored in canonical form (trailing blanks stripped) so `length()`
    // and equality on a CHAR column follow the blank-padded semantics; `VARCHAR(n)` keeps its blanks.
    let trimmed_char = bpchar_canonical(value, ty);
    let value = trimmed_char.as_ref().unwrap_or(value);
    // JSON and JSONB share one slot layout; what goes in it depends on the declared type.
    if matches!(ty, ColumnType::Json | ColumnType::Jsonb) && encode_json(value, ty, out)? {
        return Ok(());
    }
    // Encode against the physical type: `VARCHAR(n)`/`CHAR(n)` values are written exactly like
    // `TEXT` (the declared length is enforced by the desugared `CHECK`, not the encoding).
    let ty = ty.physical();
    match (value, ty) {
        (ast::Value::Bool(b), ColumnType::Bool) => out.push(u8::from(*b)),
        (ast::Value::Int(i), ColumnType::Int) => out.extend_from_slice(&i.to_le_bytes()),
        (ast::Value::Int(i), ColumnType::Float) => {
            out.extend_from_slice(&(*i as f64).to_le_bytes());
        },
        (ast::Value::Float(f), ColumnType::Float) => out.extend_from_slice(&f.to_le_bytes()),
        // A NUMERIC value (e.g. a plain decimal literal) widens into a FLOAT column.
        (ast::Value::Numeric(d), ColumnType::Float) => {
            out.extend_from_slice(&d.to_f64().to_le_bytes());
        },
        (ast::Value::Text(s), ColumnType::Text) => {
            let len = u32::try_from(s.len())
                .map_err(|_| Error::LimitExceeded("text value larger than 4 GiB".to_owned()))?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        },
        // Temporal + UUID: fixed-width integer / byte encodings.
        (ast::Value::Date(d), ColumnType::Date) => out.extend_from_slice(&d.to_le_bytes()),
        // `TIMESTAMP` and `TIMESTAMPTZ` accept each other: the two share this micros-since-epoch
        // encoding and the session time zone is fixed at UTC, so an assignment across them crosses
        // unchanged. Rows built by the DML path are already converted by [`adopt_column_type`];
        // the crossed pairs here cover the writers that encode a value directly.
        (ast::Value::Time(t), ColumnType::Time)
        | (ast::Value::TimeTz(t), ColumnType::TimeTz)
        | (
            ast::Value::Timestamp(t) | ast::Value::TimestampTz(t),
            ColumnType::Timestamp | ColumnType::TimestampTz,
        ) => {
            out.extend_from_slice(&t.to_le_bytes());
        },
        (ast::Value::Uuid(u), ColumnType::Uuid) => out.extend_from_slice(u),
        (ast::Value::Macaddr(m), ColumnType::Macaddr) => out.extend_from_slice(m),
        (ast::Value::Macaddr8(m), ColumnType::Macaddr8) => out.extend_from_slice(m),
        // GEOMETRY is stored as its canonical text form, length-prefixed like TEXT; the column's
        // kind must match the value's shape.
        (ast::Value::Geometry(g), ColumnType::Geometry(kind)) => {
            if g.kind() != kind {
                return Err(invalid(ty, &crate::geometry::format(g)));
            }
            write_geometry_text(&crate::geometry::format(g), out)?;
        },
        (ast::Value::Inet(a), ColumnType::Inet | ColumnType::Cidr) => {
            out.extend_from_slice(&a.encode());
        },
        // The column's element kind sets the bound widths the reader will use, so a range of any
        // other kind must not be written with its own widths.
        (ast::Value::Range(r), ColumnType::Range(kind)) => {
            if r.kind != kind {
                return Err(invalid(ty, &r.format()));
            }
            out.extend_from_slice(&crate::range::encode(r));
        },
        // BIT(n) requires exactly n bits; BIT VARYING(n) at most n (unbounded when None).
        (ast::Value::Bit(b), ColumnType::Bit(_) | ColumnType::VarBit(_)) => {
            check_bit_length(b.len(), ty)?;
            out.extend_from_slice(&crate::bit::encode(b));
        },
        // Implicit string coercion ("unknown literal" rule): a text value assigned to a
        // temporal/UUID column is parsed into the column's type at encode time.
        (ast::Value::Text(s), ColumnType::Date) => {
            // A well-shaped but out-of-range date reports 22008; a mis-shaped one 22007.
            let d = super::eval::date_from_text(s)?;
            out.extend_from_slice(&d.to_le_bytes());
        },
        (ast::Value::Text(s), ColumnType::Time) => {
            let t = crate::temporal::parse_time(s).ok_or_else(|| invalid(ty, s))?;
            out.extend_from_slice(&t.to_le_bytes());
        },
        (ast::Value::Text(s), ColumnType::TimeTz) => {
            let t = crate::temporal::parse_timetz(s).ok_or_else(|| invalid(ty, s))?;
            out.extend_from_slice(&t.to_le_bytes());
        },
        (ast::Value::Text(s), ColumnType::Timestamp) => {
            let t = crate::temporal::parse_timestamp(s).ok_or_else(|| invalid(ty, s))?;
            out.extend_from_slice(&t.to_le_bytes());
        },
        (ast::Value::Text(s), ColumnType::TimestampTz) => {
            let t = crate::temporal::parse_timestamptz_at(
                s,
                crate::executor::statement_tz_offset_secs(),
            )
            .ok_or_else(|| invalid(ty, s))?;
            out.extend_from_slice(&t.to_le_bytes());
        },
        (ast::Value::Text(s), ColumnType::Uuid) => {
            let u = crate::temporal::parse_uuid(s).ok_or_else(|| invalid(ty, s))?;
            out.extend_from_slice(&u);
        },
        (ast::Value::Text(s), ColumnType::Macaddr) => {
            let m = crate::macaddr::parse(s).ok_or_else(|| invalid(ty, s))?;
            out.extend_from_slice(&m);
        },
        (ast::Value::Text(s), ColumnType::Macaddr8) => {
            let m = crate::macaddr8::parse(s).ok_or_else(|| invalid(ty, s))?;
            out.extend_from_slice(&m);
        },
        (ast::Value::Text(s), ColumnType::Inet) => {
            let v = crate::inet::parse_inet(s).ok_or_else(|| invalid(ty, s))?;
            out.extend_from_slice(&v.encode());
        },
        (ast::Value::Text(s), ColumnType::Cidr) => {
            let v = crate::inet::parse_cidr(s).ok_or_else(|| invalid(ty, s))?;
            out.extend_from_slice(&v.encode());
        },
        (ast::Value::Text(s), ColumnType::Range(kind)) => {
            let r = crate::range::parse(s, kind).ok_or_else(|| invalid(ty, s))?;
            out.extend_from_slice(&crate::range::encode(&r));
        },
        // A text literal assigned to a GEOMETRY column is parsed into the column's kind, then stored
        // in its canonical text form.
        (ast::Value::Text(s), ColumnType::Geometry(kind)) => {
            let g = crate::geometry::parse(s, kind).ok_or_else(|| invalid(ty, s))?;
            write_geometry_text(&crate::geometry::format(&g), out)?;
        },
        (ast::Value::Text(s), ColumnType::Bit(_) | ColumnType::VarBit(_)) => {
            let bits = crate::bit::parse(s).ok_or_else(|| invalid(ty, s))?;
            check_bit_length(bits.len(), ty)?;
            out.extend_from_slice(&crate::bit::encode(&bits));
        },
        // NUMERIC: the value (or a coercible Int/Float/Text) rescaled to the column's
        // declared scale, precision-checked, then mantissa(16) + scale(1).
        (ast::Value::Numeric(d), ColumnType::Numeric { precision, scale }) => {
            encode_numeric(*d, precision, scale, out)?;
        },
        (ast::Value::Int(i), ColumnType::Numeric { precision, scale }) => {
            encode_numeric(crate::numeric::Decimal::from_i64(*i), precision, scale, out)?;
        },
        (ast::Value::Float(f), ColumnType::Numeric { precision, scale }) => {
            let d = crate::numeric::from_f64_input(*f)
                .map_err(|e| Error::numeric_input(e, precision, scale, &f.to_string()))?;
            encode_numeric(d, precision, scale, out)?;
        },
        (ast::Value::Text(s), ColumnType::Numeric { precision, scale }) => {
            let d = crate::numeric::parse_input(s)
                .map_err(|e| Error::numeric_input(e, precision, scale, s))?;
            encode_numeric(d, precision, scale, out)?;
        },
        // FULL-TEXT / XML: length-prefixed text. A native value is already canonical (full-text) or
        // validated (xml), so it is written as-is; the text-value arms below parse or validate first.
        (ast::Value::Tsvector(s), ColumnType::Tsvector)
        | (ast::Value::Tsquery(s), ColumnType::Tsquery)
        | (ast::Value::Xml(s), ColumnType::Xml) => put_fulltext_text(s, out)?,
        // ENUM: the u32 declaration-order ordinal, then the length-prefixed label text.
        (ast::Value::Enum { ordinal, label }, ColumnType::Enum) => {
            out.extend_from_slice(&ordinal.to_le_bytes());
            put_fulltext_text(label, out)?;
        },
        (ast::Value::Text(s), ColumnType::Tsvector) => {
            put_fulltext_text(&crate::fts::parse_tsvector(s)?, out)?;
        },
        (ast::Value::Text(s), ColumnType::Tsquery) => {
            put_fulltext_text(&crate::fts::parse_tsquery(s)?, out)?;
        },
        // XML: a text value is validated as well-formed content on the way in (loud error if bad).
        (ast::Value::Text(s), ColumnType::Xml) => {
            crate::xml::validate(s, crate::xml::XmlMode::Content).map_err(|why| Error::Coded {
                message: format!("invalid XML content: {why}"),
                sqlstate: "2200N", // invalid_xml_content
            })?;
            put_fulltext_text(s, out)?;
        },
        // INTERVAL: months(4) + days(4) + micros(8). A text value is parsed.
        (ast::Value::Interval(iv), ColumnType::Interval) => put_interval(*iv, out),
        (ast::Value::Text(s), ColumnType::Interval) => {
            let iv = crate::interval::Interval::parse(s).ok_or_else(|| invalid(ty, s))?;
            put_interval(iv, out);
        },
        // ARRAY: an ARRAY[...] value, or a `{a,b,c}` array text literal.
        (ast::Value::Array(items), ColumnType::Array(elem)) => {
            encode_array(items, elem.column_type(), out, 1)?;
        },
        (ast::Value::Text(s), ColumnType::Array(elem)) => {
            // Parse `{a,b,c}` + coerce each token to the element type via the shared helper.
            let items = super::eval::parse_text_array(s, super::eval::element_cast_type(elem))?;
            encode_array(&items, elem.column_type(), out, 1)?;
        },
        // VECTOR: `[count u32]` then each component as a little-endian f32. A `[..]` text
        // literal is parsed first. Both forms are checked against the column's declared dimension.
        (ast::Value::Vector(v), ColumnType::Vector(dim)) => encode_vector(v, dim, out)?,
        (ast::Value::Text(s), ColumnType::Vector(dim)) => {
            let v = crate::vector::parse(s).ok_or_else(|| invalid(ty, s))?;
            encode_vector(&v, dim, out)?;
        },
        // BYTEA: length-prefixed raw bytes. A text value is parsed as the `\x<hex>` form.
        (ast::Value::Bytes(b), ColumnType::Bytes) => put_bytes(b, out)?,
        (ast::Value::Text(s), ColumnType::Bytes) => {
            let b = crate::executor::eval::parse_bytea(s).ok_or_else(|| invalid(ty, s))?;
            put_bytes(&b, out)?;
        },
        _ => {
            return Err(Error::TypeMismatch {
                context: "tuple encode".to_owned(),
                expected: ty,
                found: runtime_type_of(value),
            });
        },
    }
    Ok(())
}

/// Encode an array: `[count u32]` then each element as `[tag(1)]` + (if present) its scalar
/// encoding. Each element is coerced to `elem_ty` via [`encode_value`]. `depth` is this array's
/// nesting level (1 = the column value itself); past [`MAX_ARRAY_DIMS`] is a typed error.
fn encode_array(
    items: &[ast::Value],
    elem_ty: ColumnType,
    out: &mut Vec<u8>,
    depth: usize,
) -> Result<(), Error> {
    if depth > MAX_ARRAY_DIMS {
        return Err(array_dims_exceeded(depth));
    }
    let count = u32::try_from(items.len())
        .map_err(|_| Error::LimitExceeded("array longer than 4 G elements".to_owned()))?;
    out.extend_from_slice(&count.to_le_bytes());
    for item in items {
        match item {
            ast::Value::Null => out.push(TAG_NULL),
            // A sub-array of a multidimensional value nests recursively at the same element type.
            ast::Value::Array(sub) => {
                out.push(TAG_ARRAY);
                encode_array(sub, elem_ty, out, depth + 1)?;
            },
            _ => {
                out.push(TAG_PRESENT);
                encode_value(item, elem_ty, out)?;
            },
        }
    }
    Ok(())
}

/// Decode one array payload (`[count u32]` then tagged elements) at `elem_ty`, recursively for
/// nested sub-arrays. Returns the items and the position past the payload. `depth` is this
/// array's nesting level; the encoder never writes past [`MAX_ARRAY_DIMS`], so deeper bytes are
/// corruption (and the bound keeps a corrupt tuple from recursing without limit).
fn decode_array_items(
    bytes: &[u8],
    pos: usize,
    elem_ty: ColumnType,
    depth: usize,
) -> Result<(Vec<ast::Value>, usize), Error> {
    if depth > MAX_ARRAY_DIMS {
        return Err(Error::MalformedTuple { offset: pos });
    }
    let count = u32::from_le_bytes(read_array::<4>(bytes, pos)?) as usize;
    let mut p = pos + 4;
    // Each element is at least its 1-byte tag, so a `count` larger than the bytes that remain is
    // corrupt — reject up front rather than spinning the loop.
    if count > bytes.len().saturating_sub(p) {
        return Err(Error::MalformedTuple { offset: pos });
    }
    let mut items = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let tag = *bytes.get(p).ok_or(Error::MalformedTuple { offset: p })?;
        p += 1;
        match tag {
            TAG_NULL => items.push(ast::Value::Null),
            TAG_PRESENT => {
                let (v, next) = decode_value(bytes, p, elem_ty)?;
                items.push(v);
                p = next;
            },
            TAG_ARRAY => {
                let (sub, next) = decode_array_items(bytes, p, elem_ty, depth + 1)?;
                items.push(ast::Value::Array(sub));
                p = next;
            },
            // An unknown element tag is corruption (matches the top-level decode).
            _ => return Err(Error::MalformedTuple { offset: p - 1 }),
        }
    }
    Ok((items, p))
}

/// Parse an array text literal `{a,b,c}` into text elements (the bare token `NULL` →
/// `Value::Null`). Each element is coerced to the column's element type at encode time. A
/// double-quoted element (`{"a,b","x\"y"}`) is taken literally with `\` escapes removed and is always
/// text (a quoted `"null"` is the string, not the null token) — the inverse of [`crate::display`]'s
/// array rendering, so the form round-trips. A `{`-opened element is a nested sub-array
/// (multidimensional form), parsed in place one level deeper — never past [`MAX_ARRAY_DIMS`].
///
/// This is the lenient form (`None` for any failure) used where a bad literal simply yields
/// `NULL`; [`parse_array_text_checked`] tells a malformed literal from an over-deep one.
pub(crate) fn parse_array_text(s: &str) -> Option<Vec<ast::Value>> {
    parse_array_text_checked(s).ok()
}

/// [`parse_array_text`] with the failure reason, so a cast can raise the dimension limit as its
/// own typed error rather than an "invalid input" one.
pub(crate) fn parse_array_text_checked(s: &str) -> Result<Vec<ast::Value>, ArrayTextError> {
    let mut chars = s.trim().chars().peekable();
    if chars.next() != Some('{') {
        return Err(ArrayTextError::Malformed);
    }
    let elems = parse_array_body(&mut chars, 1)?;
    skip_array_spaces(&mut chars);
    // Anything after the outermost closing brace is malformed.
    if chars.next().is_some() {
        return Err(ArrayTextError::Malformed);
    }
    Ok(elems)
}

/// Parse the elements after an opening `{` up to and including the matching `}`. `depth` is the
/// nesting level of this array (1 = outermost); a `{` inside opens a sub-array one level deeper,
/// and past [`MAX_ARRAY_DIMS`] the literal is refused before any further recursion — the bound on
/// the parser's stack use is this constant, not the input.
fn parse_array_body(
    chars: &mut std::iter::Peekable<std::str::Chars>,
    depth: usize,
) -> Result<Vec<ast::Value>, ArrayTextError> {
    if depth > MAX_ARRAY_DIMS {
        return Err(ArrayTextError::TooDeep(depth));
    }
    let mut elems = Vec::new();
    skip_array_spaces(chars);
    if chars.peek() == Some(&'}') {
        chars.next();
        return Ok(elems);
    }
    loop {
        skip_array_spaces(chars);
        let elem = if chars.peek() == Some(&'{') {
            chars.next();
            ast::Value::Array(parse_array_body(chars, depth + 1)?)
        } else {
            parse_one_array_element(chars).ok_or(ArrayTextError::Malformed)?
        };
        elems.push(elem);
        skip_array_spaces(chars);
        match chars.next() {
            // A comma separates elements; the loop continues to the next one.
            Some(',') => {},
            // The matching close brace ends this array.
            Some('}') => return Ok(elems),
            // A stray character after an element (e.g. a closing quote mid-token), or running out of
            // input before the close brace, is malformed.
            _ => return Err(ArrayTextError::Malformed),
        }
    }
}

/// Consume any run of whitespace between array elements and delimiters.
fn skip_array_spaces(chars: &mut std::iter::Peekable<std::str::Chars>) {
    while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
        chars.next();
    }
}

/// Parse one scalar array element, starting at its first non-space character (a `{`-opened
/// sub-array is handled by [`parse_array_body`]). A `"`-quoted element reads to the matching
/// unescaped quote (`\` escapes the next character) and is always text; an unquoted run reads up to
/// the next `,` or the closing `}`, trims, and maps the bare token `NULL` to [`ast::Value::Null`].
/// Returns `None` on an unterminated quote.
fn parse_one_array_element(chars: &mut std::iter::Peekable<std::str::Chars>) -> Option<ast::Value> {
    if chars.peek() == Some(&'"') {
        chars.next();
        let mut buf = String::new();
        loop {
            match chars.next()? {
                '\\' => buf.push(chars.next()?),
                '"' => break,
                c => buf.push(c),
            }
        }
        Some(ast::Value::Text(buf))
    } else {
        let mut buf = String::new();
        while let Some(&c) = chars.peek() {
            if c == ',' || c == '}' {
                break;
            }
            buf.push(c);
            chars.next();
        }
        let token = buf.trim();
        if token.eq_ignore_ascii_case("null") {
            Some(ast::Value::Null)
        } else {
            Some(ast::Value::Text(token.to_owned()))
        }
    }
}

/// The error for a vector of `got` components given where a `VECTOR(dim)` goes: an invalid value
/// (`22P02`) that names both dimensions.
pub(crate) fn vector_dimension_mismatch(dim: u32, got: usize) -> Error {
    Error::Coded {
        message: format!("expected {dim} dimensions, not {got}"),
        sqlstate: "22P02",
    }
}

/// The error for a vector of no components, read where a vector goes: no vector type has zero
/// dimensions, so `[]` is none (`22P02`).
pub(crate) fn empty_vector() -> Error {
    Error::Coded {
        message: "a vector must have at least 1 dimension".to_owned(),
        sqlstate: "22P02",
    }
}

/// Encode a vector: `[count u32]` then each component as a little-endian `f32`. The number
/// of components must equal the column's declared dimension `dim` (a mismatch is a typed error).
fn encode_vector(v: &[f32], dim: u32, out: &mut Vec<u8>) -> Result<(), Error> {
    if v.len() as u64 != u64::from(dim) {
        return Err(vector_dimension_mismatch(dim, v.len()));
    }
    out.extend_from_slice(&dim.to_le_bytes());
    for &x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    Ok(())
}

/// Write an interval as months(4) + days(4) + micros(8).
fn put_interval(iv: crate::interval::Interval, out: &mut Vec<u8>) {
    out.extend_from_slice(&iv.months.to_le_bytes());
    out.extend_from_slice(&iv.days.to_le_bytes());
    out.extend_from_slice(&iv.micros.to_le_bytes());
}

/// Write a JSON document as length-prefixed text.
fn put_json_text(s: &str, out: &mut Vec<u8>) -> Result<(), Error> {
    let len = u32::try_from(s.len())
        .map_err(|_| Error::LimitExceeded("JSON value larger than 4 GiB".to_owned()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

/// Write a `json` value kept as its input text: [`crate::json_text::TEXT_TAG`], then the text, in
/// the length-prefixed slot (the length counts the tag).
fn put_json_kept_text(s: &str, out: &mut Vec<u8>) -> Result<(), Error> {
    let len = s
        .len()
        .checked_add(1)
        .and_then(|len| u32::try_from(len).ok())
        .ok_or_else(|| Error::LimitExceeded("JSON value larger than 4 GiB".to_owned()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.push(crate::json_text::TEXT_TAG);
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

/// Encode a value into a `json` or `jsonb` column of declared type `ty`, returning `false` for a
/// value of another type (left to the general mismatch handling).
///
/// A `jsonb` column stores the canonical compact text, as it always has: a `jsonb` value as is, a
/// `json` value or a text parsed and canonicalized. A `json` column stores the text as given (see
/// [`crate::json_text`]): a `json` value's text, a text once it validates, or a `jsonb` value's
/// display text, which is what assigning a `jsonb` value to a `json` column gives.
fn encode_json(value: &ast::Value, ty: ColumnType, out: &mut Vec<u8>) -> Result<bool, Error> {
    match (value, ty) {
        (ast::Value::Json(s), ColumnType::Jsonb) => put_json_text(s, out)?,
        (ast::Value::JsonText(s) | ast::Value::Text(s), ColumnType::Jsonb) => {
            let canon = {
                let _tree = super::eval::hold_tree(crate::json::tree_size(s))?;
                crate::json::canonicalize(s).ok_or_else(|| invalid(ty, s))?
            };
            put_json_text(&canon, out)?;
        },
        (ast::Value::JsonText(s), _) => put_json_kept_text(s, out)?,
        (ast::Value::Text(s), _) => {
            if !crate::json_text::validate(s) {
                return Err(invalid(ty, s));
            }
            put_json_kept_text(s, out)?;
        },
        (ast::Value::Json(s), _) => put_json_kept_text(&crate::json::display_form(s), out)?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// Write a `tsvector`/`tsquery` canonical text form as length-prefixed text.
fn put_fulltext_text(s: &str, out: &mut Vec<u8>) -> Result<(), Error> {
    let len = u32::try_from(s.len())
        .map_err(|_| Error::LimitExceeded("full-text value larger than 4 GiB".to_owned()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

/// Encode a `BYTEA` value: a `u32` length prefix then the raw bytes.
fn put_bytes(b: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    let len = u32::try_from(b.len())
        .map_err(|_| Error::LimitExceeded("BYTEA value larger than 4 GiB".to_owned()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(b);
    Ok(())
}

/// The length rule for storing a bit string of `len` bits into a column of type `ty`: `BIT(n)` takes
/// exactly `n` bits (`22026` otherwise) and `BIT VARYING(n)` at most `n` (`22001` otherwise). An
/// assignment never pads or truncates; only an explicit cast does.
fn check_bit_length(len: usize, ty: ColumnType) -> Result<(), Error> {
    match ty {
        ColumnType::Bit(n) if len != n as usize => Err(Error::Coded {
            message: format!("bit string length {len} does not match type bit({n})"),
            sqlstate: "22026", // string_data_length_mismatch
        }),
        ColumnType::VarBit(Some(n)) if len > n as usize => Err(Error::Coded {
            message: format!("bit string too long for type bit varying({n})"),
            sqlstate: "22001", // string_data_right_truncation
        }),
        _ => Ok(()),
    }
}

/// Build an `InvalidValue` error for a string literal that does not parse as `ty`.
fn invalid(ty: ColumnType, value: &str) -> Error {
    Error::InvalidValue {
        ty,
        value: value.to_owned(),
    }
}

/// Encode a `NUMERIC` value: rescale to the column's declared `scale` when constrained
/// (`precision > 0`), reject values exceeding the declared `precision`, then write the 16-byte
/// mantissa + 1-byte scale. An unconstrained column (`precision == 0`) keeps the value's own scale.
fn encode_numeric(
    value: crate::numeric::Decimal,
    precision: u8,
    scale: u8,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let d = if precision == 0 {
        value
    } else {
        // A number that parses but does not fit is out of range (`22003`), as for the cast: the
        // text was a valid number, so it is not an invalid representation.
        let rescaled = value
            .rescale(scale)
            .ok_or_else(|| Error::numeric_field_overflow(precision, scale))?;
        if rescaled.required_precision() > u32::from(precision) {
            return Err(Error::numeric_field_overflow(precision, scale));
        }
        rescaled
    };
    out.extend_from_slice(&d.mantissa.to_le_bytes());
    out.push(d.scale);
    Ok(())
}

/// Read one field's NULL/PRESENT tag: `(present, payload position)`, the tag step the
/// vectorized typed builders walk tuples with. Same semantics as the inline tag
/// handling in [`decode`]/[`decode_projected`], including the error offset for an unknown tag.
#[inline]
pub(crate) fn field_tag(bytes: &[u8], pos: usize) -> Result<(bool, usize), Error> {
    let tag = *bytes
        .get(pos)
        .ok_or(Error::MalformedTuple { offset: pos })?;
    match tag {
        TAG_NULL => Ok((false, pos + 1)),
        TAG_PRESENT => Ok((true, pos + 1)),
        _ => Err(Error::MalformedTuple { offset: pos }),
    }
}

/// The shared leaf readers: [`decode_value`] and the vectorized typed builders both
/// parse fixed-width payloads through these, so the row and columnar paths read identical bytes
/// by construction. Each returns `(value, next position)`.
#[inline]
pub(crate) fn read_bool_field(bytes: &[u8], pos: usize) -> Result<(bool, usize), Error> {
    let b = *bytes
        .get(pos)
        .ok_or(Error::MalformedTuple { offset: pos })?;
    Ok((b != 0, pos + 1))
}

/// See [`read_bool_field`].
#[inline]
pub(crate) fn read_i64_field(bytes: &[u8], pos: usize) -> Result<(i64, usize), Error> {
    let arr = read_array::<8>(bytes, pos)?;
    Ok((i64::from_le_bytes(arr), pos + 8))
}

/// See [`read_bool_field`].
#[inline]
pub(crate) fn read_f64_field(bytes: &[u8], pos: usize) -> Result<(f64, usize), Error> {
    let arr = read_array::<8>(bytes, pos)?;
    Ok((f64::from_le_bytes(arr), pos + 8))
}

/// Text leaf reader: a length-prefixed, UTF-8-validated **borrowed** `&str` and
/// the next position — the caller decides whether to own it ([`decode_value`] builds a `String`;
/// the vectorized text builder appends the bytes straight into its offsets+data buffers).
#[inline]
pub(crate) fn read_text_field(bytes: &[u8], pos: usize) -> Result<(&str, usize), Error> {
    let (slice, end) = read_bytes_field(bytes, pos)?;
    let text = std::str::from_utf8(slice).map_err(|_| Error::MalformedTuple { offset: pos + 4 })?;
    Ok((text, end))
}

/// The bytes of a length-prefixed text field at `pos`, borrowed and not checked to be UTF-8, and
/// the next position: the layout [`read_text_field`] reads.
#[inline]
fn read_bytes_field(bytes: &[u8], pos: usize) -> Result<(&[u8], usize), Error> {
    let arr = read_array::<4>(bytes, pos)?;
    let len = u32::from_le_bytes(arr) as usize;
    let start = pos + 4;
    let end = start
        .checked_add(len)
        .ok_or(Error::MalformedTuple { offset: start })?;
    let slice = bytes
        .get(start..end)
        .ok_or(Error::MalformedTuple { offset: start })?;
    Ok((slice, end))
}

/// Decode one PRESENT field's payload at `pos` (the byte after its tag) — the entry the
/// vectorized builders' fallback uses for non-fixed-width types.
#[inline]
pub(crate) fn decode_present_value(
    bytes: &[u8],
    pos: usize,
    ty: ColumnType,
) -> Result<(ast::Value, usize), Error> {
    decode_value(bytes, pos, ty)
}

#[allow(
    clippy::too_many_lines,
    reason = "one arm per ColumnType; flatter than dispatching to per-type helpers"
)]
fn decode_value(bytes: &[u8], pos: usize, ty: ColumnType) -> Result<(ast::Value, usize), Error> {
    match ty {
        ColumnType::Bool => {
            let (b, next) = read_bool_field(bytes, pos)?;
            Ok((ast::Value::Bool(b), next))
        },
        // SMALLINT/BIGINT are stored as the same 64-bit integer as INT (encode_value normalized via
        // `physical()`), so they decode identically.
        ColumnType::Int | ColumnType::SmallInt | ColumnType::BigInt => {
            let (v, next) = read_i64_field(bytes, pos)?;
            Ok((ast::Value::Int(v), next))
        },
        // REAL decodes identically to FLOAT (stored as the same 64-bit double).
        ColumnType::Float | ColumnType::Real => {
            let (v, next) = read_f64_field(bytes, pos)?;
            Ok((ast::Value::Float(v), next))
        },
        // Temporal + UUID.
        ColumnType::Date => {
            let arr = read_array::<4>(bytes, pos)?;
            Ok((ast::Value::Date(i32::from_le_bytes(arr)), pos + 4))
        },
        ColumnType::Time => {
            let arr = read_array::<8>(bytes, pos)?;
            Ok((ast::Value::Time(i64::from_le_bytes(arr)), pos + 8))
        },
        ColumnType::Timestamp => {
            let arr = read_array::<8>(bytes, pos)?;
            Ok((ast::Value::Timestamp(i64::from_le_bytes(arr)), pos + 8))
        },
        ColumnType::TimestampTz => {
            let arr = read_array::<8>(bytes, pos)?;
            Ok((ast::Value::TimestampTz(i64::from_le_bytes(arr)), pos + 8))
        },
        ColumnType::TimeTz => {
            let arr = read_array::<8>(bytes, pos)?;
            Ok((ast::Value::TimeTz(i64::from_le_bytes(arr)), pos + 8))
        },
        ColumnType::Uuid => {
            let arr = read_array::<16>(bytes, pos)?;
            Ok((ast::Value::Uuid(arr), pos + 16))
        },
        ColumnType::Macaddr => {
            let arr = read_array::<6>(bytes, pos)?;
            Ok((ast::Value::Macaddr(arr), pos + 6))
        },
        ColumnType::Macaddr8 => {
            let arr = read_array::<8>(bytes, pos)?;
            Ok((ast::Value::Macaddr8(arr), pos + 8))
        },
        // GEOMETRY: length-prefixed canonical text, re-parsed into the column's kind.
        ColumnType::Geometry(kind) => {
            let (text, next) = read_text_field(bytes, pos)?;
            let g =
                crate::geometry::parse(text, kind).ok_or(Error::MalformedTuple { offset: pos })?;
            Ok((ast::Value::Geometry(g), next))
        },
        // INET/CIDR are self-describing: the flags byte's family bit sets the total length (2-byte
        // header + 4 or 16 address octets).
        ColumnType::Inet | ColumnType::Cidr => {
            let flags = *bytes
                .get(pos)
                .ok_or(Error::MalformedTuple { offset: pos })?;
            let n = if flags & 2 != 0 { 18 } else { 6 };
            let slice = bytes
                .get(pos..pos + n)
                .ok_or(Error::MalformedTuple { offset: pos })?;
            let v = crate::inet::InetAddr::decode(slice)
                .ok_or(Error::MalformedTuple { offset: pos })?;
            Ok((ast::Value::Inet(v), pos + n))
        },
        // BIT/BIT VARYING are self-describing: a u32 bit-count then the packed bytes.
        ColumnType::Bit(_) | ColumnType::VarBit(_) => {
            let (bits, new_pos) =
                crate::bit::decode(bytes, pos).ok_or(Error::MalformedTuple { offset: pos })?;
            Ok((ast::Value::Bit(bits), new_pos))
        },
        // A range is a flags byte then its finite bounds (sized by the element kind).
        ColumnType::Range(kind) => {
            let (r, new_pos) = crate::range::decode(bytes, pos, kind)
                .ok_or(Error::MalformedTuple { offset: pos })?;
            Ok((ast::Value::Range(Box::new(r)), new_pos))
        },
        // JSON / JSONB: length-prefixed text. A `json` column reads a value kept as its input
        // text, or an earlier release's canonical text as the display text it was shown as; a
        // `jsonb` column reads the canonical text (see `crate::json_text`).
        ColumnType::Json | ColumnType::Jsonb => {
            let arr = read_array::<4>(bytes, pos)?;
            let len = u32::from_le_bytes(arr) as usize;
            let start = pos + 4;
            let end = start
                .checked_add(len)
                .ok_or(Error::MalformedTuple { offset: start })?;
            let slice = bytes
                .get(start..end)
                .ok_or(Error::MalformedTuple { offset: start })?;
            let text =
                std::str::from_utf8(slice).map_err(|_| Error::MalformedTuple { offset: start })?;
            let value = if ty == ColumnType::Json {
                ast::Value::JsonText(crate::json_text::from_stored(text))
            } else {
                ast::Value::Json(crate::json_text::stored_as_jsonb(text))
            };
            Ok((value, end))
        },
        // FULL-TEXT: length-prefixed canonical text, wrapped back into its native value.
        ColumnType::Tsvector | ColumnType::Tsquery => {
            let (text, next) = read_text_field(bytes, pos)?;
            let value = if matches!(ty, ColumnType::Tsvector) {
                ast::Value::Tsvector(text.to_owned())
            } else {
                ast::Value::Tsquery(text.to_owned())
            };
            Ok((value, next))
        },
        // XML: length-prefixed text stored verbatim.
        ColumnType::Xml => {
            let (text, next) = read_text_field(bytes, pos)?;
            Ok((ast::Value::Xml(text.to_owned()), next))
        },
        // ENUM: a u32 declaration-order ordinal, then the length-prefixed label text. The ordinal is
        // stored so comparison never needs the enum type's label list at read time.
        ColumnType::Enum => {
            let ordinal = u32::from_le_bytes(read_array::<4>(bytes, pos)?);
            let (text, next) = read_text_field(bytes, pos + 4)?;
            Ok((
                ast::Value::Enum {
                    ordinal,
                    label: text.to_owned(),
                },
                next,
            ))
        },
        // NUMERIC: 16-byte i128 mantissa + 1-byte scale.
        ColumnType::Numeric { .. } => {
            let mant = i128::from_le_bytes(read_array::<16>(bytes, pos)?);
            let scale = *bytes
                .get(pos + 16)
                .ok_or(Error::MalformedTuple { offset: pos + 16 })?;
            // Reject a corrupt/out-of-range scale rather than building an unrepresentable Decimal
            // (the codec/arithmetic only carry up to MAX_SCALE fractional digits) — but the reserved
            // NaN sentinel scale is a valid encoding of the not-a-number numeric.
            if scale > crate::numeric::MAX_SCALE && scale != crate::numeric::NAN_SCALE {
                return Err(Error::MalformedTuple { offset: pos + 16 });
            }
            Ok((
                ast::Value::Numeric(crate::numeric::Decimal {
                    mantissa: mant,
                    scale,
                }),
                pos + 17,
            ))
        },
        // INTERVAL: months(i32) + days(i32) + micros(i64) = 16 bytes.
        ColumnType::Interval => {
            let months = i32::from_le_bytes(read_array::<4>(bytes, pos)?);
            let days = i32::from_le_bytes(read_array::<4>(bytes, pos + 4)?);
            let micros = i64::from_le_bytes(read_array::<8>(bytes, pos + 8)?);
            Ok((
                ast::Value::Interval(crate::interval::Interval {
                    months,
                    days,
                    micros,
                }),
                pos + 16,
            ))
        },
        // ARRAY: [count u32] then each element as [tag(1)] + its encoding — a scalar for
        // TAG_PRESENT, a recursive sub-array for TAG_ARRAY.
        ColumnType::Array(elem) => {
            let (items, p) = decode_array_items(bytes, pos, elem.column_type(), 1)?;
            Ok((ast::Value::Array(items), p))
        },
        // VECTOR: [count u32] then count little-endian f32 components. The stored count must
        // equal the column's declared dimension; anything else is corruption.
        ColumnType::Vector(dim) => {
            let count = u32::from_le_bytes(read_array::<4>(bytes, pos)?);
            if count != dim {
                return Err(Error::MalformedTuple { offset: pos });
            }
            let mut p = pos + 4;
            let mut v = Vec::with_capacity(count as usize);
            for _ in 0..count {
                v.push(f32::from_le_bytes(read_array::<4>(bytes, p)?));
                p += 4;
            }
            Ok((ast::Value::Vector(v), p))
        },
        // VARCHAR/CHAR values are encoded identically to TEXT (`ColumnType::physical`).
        ColumnType::Text | ColumnType::VarChar(_) | ColumnType::Char(_) => {
            let (text, end) = read_text_field(bytes, pos)?;
            Ok((ast::Value::Text(text.to_owned()), end))
        },
        // BYTEA: a u32 length prefix then the raw bytes (mirrors the TEXT layout).
        ColumnType::Bytes => {
            let arr = read_array::<4>(bytes, pos)?;
            let len = u32::from_le_bytes(arr) as usize;
            let start = pos + 4;
            let end = start
                .checked_add(len)
                .ok_or(Error::MalformedTuple { offset: start })?;
            let slice = bytes
                .get(start..end)
                .ok_or(Error::MalformedTuple { offset: start })?;
            Ok((ast::Value::Bytes(slice.to_vec()), end))
        },
    }
}

fn read_array<const N: usize>(bytes: &[u8], pos: usize) -> Result<[u8; N], Error> {
    let slice = bytes
        .get(pos..pos + N)
        .ok_or(Error::MalformedTuple { offset: pos })?;
    slice
        .try_into()
        .map_err(|_| Error::MalformedTuple { offset: pos })
}

pub(crate) fn runtime_type_of(value: &ast::Value) -> ColumnType {
    match value {
        ast::Value::Null | ast::Value::Bool(_) => ColumnType::Bool,
        ast::Value::Int(_) => ColumnType::Int,
        ast::Value::Float(_) => ColumnType::Float,
        ast::Value::Text(_) => ColumnType::Text,
        ast::Value::Date(_) => ColumnType::Date,
        ast::Value::Time(_) => ColumnType::Time,
        ast::Value::Timestamp(_) => ColumnType::Timestamp,
        ast::Value::TimestampTz(_) => ColumnType::TimestampTz,
        ast::Value::TimeTz(_) => ColumnType::TimeTz,
        ast::Value::Uuid(_) => ColumnType::Uuid,
        ast::Value::Macaddr(_) => ColumnType::Macaddr,
        ast::Value::Macaddr8(_) => ColumnType::Macaddr8,
        ast::Value::Geometry(g) => ColumnType::Geometry(g.kind()),
        ast::Value::Tsvector(_) => ColumnType::Tsvector,
        ast::Value::Tsquery(_) => ColumnType::Tsquery,
        ast::Value::Xml(_) => ColumnType::Xml,
        ast::Value::Enum { .. } => ColumnType::Enum,
        ast::Value::Inet(a) => a.column_type(),
        ast::Value::Bit(b) => crate::bit::column_type(b),
        ast::Value::Range(r) => ColumnType::Range(r.kind),
        ast::Value::Numeric(_) => ColumnType::Numeric {
            precision: 0,
            scale: 0,
        },
        ast::Value::Json(_) | ast::Value::JsonText(_) => ColumnType::Json,
        ast::Value::Interval(_) => ColumnType::Interval,
        ast::Value::Array(items) => ColumnType::Array(array_elem_of(items)),
        #[allow(
            clippy::cast_possible_truncation,
            reason = "vector dim fits u32 by construction"
        )]
        ast::Value::Vector(v) => ColumnType::Vector(v.len() as u32),
        ast::Value::Bytes(_) => ColumnType::Bytes,
    }
}

/// Infer an array's element type from its first non-NULL element, defaulting to `Int` for an empty
/// or all-NULL array. Best-effort inference for already-validated/constructed arrays (and
/// error messages); the analyzer uses [`array_elem_checked`] to reject heterogeneous literals.
pub(crate) fn array_elem_of(items: &[ast::Value]) -> ArrayElem {
    items
        .iter()
        .find(|v| !matches!(v, ast::Value::Null))
        .map_or(ArrayElem::Int, |v| match v {
            // A multidimensional value's element type is its leaves' type, one level down.
            ast::Value::Array(inner) => array_elem_of(inner),
            other => ArrayElem::from_column_type(runtime_type_of(other)).unwrap_or(ArrayElem::Int),
        })
}

/// Element type of an array literal, requiring every non-NULL element to share one runtime type:
/// a heterogeneous `{1, 'a'}` is rejected here at analysis time rather than silently
/// inferring the element type from the first element (and only failing later, per-element, at
/// encode). An empty or all-NULL array defaults to `Int`, matching [`array_elem_of`].
pub(crate) fn array_elem_checked(items: &[ast::Value]) -> Result<ArrayElem, Error> {
    let mut elem: Option<ColumnType> = None;
    for v in items {
        if matches!(v, ast::Value::Null) {
            continue;
        }
        let ty = runtime_type_of(v);
        match elem {
            None => elem = Some(ty),
            Some(prev) if prev != ty => {
                return Err(Error::TypeMismatch {
                    context: "array literal elements must share one type".to_owned(),
                    expected: prev,
                    found: ty,
                });
            },
            Some(_) => {},
        }
    }
    Ok(elem
        .and_then(|ty| match ty {
            // Sub-arrays of a multidimensional literal: the leaf type is the element type.
            ColumnType::Array(e) => Some(e),
            other => ArrayElem::from_column_type(other),
        })
        .unwrap_or(ArrayElem::Int))
}

#[cfg(test)]
mod tests {
    use super::{
        ArrayTextError, TAG_ARRAY, TAG_PRESENT, array_elem_checked, decode, encode, leading_fields,
        leading_text, leading_texts, parse_array_text_checked,
    };
    use crate::ast::Value;
    use crate::error::Error;
    use nusadb_core::ColumnType;
    use nusadb_core::engine::ArrayElem;

    /// The first column of a stored row is read in place when it is present text, and refused
    /// otherwise: `NULL`, another type, or a row cut short.
    #[test]
    fn the_leading_texts_of_a_row_are_read_in_place() {
        let row = encode(
            &[
                Value::Text("a".to_owned()),
                Value::Text("bc".to_owned()),
                Value::Text(String::new()),
            ],
            &[ColumnType::Text; 3],
        )
        .unwrap();
        assert_eq!(leading_texts::<3>(&row), Some(["a", "bc", ""]));
        assert_eq!(leading_texts::<2>(&row), Some(["a", "bc"]));
        assert_eq!(leading_texts::<4>(&row), None);
        let null = encode(
            &[Value::Text("a".to_owned()), Value::Null],
            &[ColumnType::Text; 2],
        )
        .unwrap();
        assert_eq!(leading_texts::<2>(&null), None);
        assert_eq!(leading_texts::<1>(row.get(..3).unwrap()), None);
    }

    /// The leading fields of a row are the stored bytes of its leading text columns, multibyte
    /// names included, read without a UTF-8 check: a field that is not UTF-8 is still read (only
    /// [`leading_texts`] refuses it), and `NULL`, a missing column or a row cut short are refused.
    #[test]
    fn the_leading_fields_of_a_row_are_its_stored_bytes() {
        let row = encode(
            &[
                Value::Text("bj\u{f8}rn".to_owned()),
                Value::Text("a.b c".to_owned()),
                Value::Text(String::new()),
            ],
            &[ColumnType::Text; 3],
        )
        .unwrap();
        assert_eq!(
            leading_fields::<3>(&row),
            Some(["bj\u{f8}rn".as_bytes(), b"a.b c".as_slice(), b"".as_slice()])
        );
        assert_eq!(leading_fields::<1>(&row), Some(["bj\u{f8}rn".as_bytes()]));
        assert_eq!(leading_fields::<4>(&row), None);
        assert_eq!(leading_fields::<1>(row.get(..4).unwrap()), None);
        let null = encode(
            &[Value::Text("a".to_owned()), Value::Null],
            &[ColumnType::Text; 2],
        )
        .unwrap();
        assert_eq!(leading_fields::<2>(&null), None);
        // A first field holding half of a two-byte character.
        let mut cut = vec![TAG_PRESENT];
        cut.extend_from_slice(&3_u32.to_le_bytes());
        cut.extend_from_slice(b"bj\xc3");
        assert_eq!(leading_fields::<1>(&cut), Some([b"bj\xc3".as_slice()]));
        assert_eq!(leading_texts::<1>(&cut), None);
        assert!(decode(&cut, &[ColumnType::Text]).is_err());
    }

    #[test]
    fn the_leading_text_of_a_row_is_its_first_text_column() {
        let both = [ColumnType::Text, ColumnType::Text];
        let row = encode(
            &[
                Value::Text("mv_one".to_owned()),
                Value::Text("SELECT 1".to_owned()),
            ],
            &both,
        )
        .unwrap();
        assert_eq!(leading_text(&row), Some("mv_one"));
        let null = encode(&[Value::Null, Value::Text("x".to_owned())], &both).unwrap();
        assert_eq!(leading_text(&null), None);
        let number = encode(&[Value::Int(7)], &[ColumnType::Int]).unwrap();
        assert_eq!(leading_text(&number), None);
        assert_eq!(leading_text(row.get(..4).unwrap()), None);
        assert_eq!(leading_text(&[]), None);
    }

    #[test]
    fn array_elem_checked_requires_homogeneous_elements() {
        // Homogeneous arrays infer the element type; NULLs are skipped.
        assert_eq!(
            array_elem_checked(&[Value::Int(1), Value::Null, Value::Int(2)]).unwrap(),
            ArrayElem::Int
        );
        assert_eq!(
            array_elem_checked(&[Value::Text("a".to_owned())]).unwrap(),
            ArrayElem::Text
        );
        // A multidimensional literal reports its leaves' type, and mismatched sub-arrays are
        // rejected like mismatched scalars.
        assert_eq!(
            array_elem_checked(&[Value::Array(vec![Value::Text("a".to_owned())])]).unwrap(),
            ArrayElem::Text
        );
        assert!(
            array_elem_checked(&[
                Value::Array(vec![Value::Int(1)]),
                Value::Array(vec![Value::Text("a".to_owned())]),
            ])
            .is_err()
        );
        // Empty / all-NULL default to Int (matching array_elem_of).
        assert_eq!(array_elem_checked(&[]).unwrap(), ArrayElem::Int);
        assert_eq!(array_elem_checked(&[Value::Null]).unwrap(), ArrayElem::Int);
        // A heterogeneous array is rejected rather than inferring from the first element.
        assert!(matches!(
            array_elem_checked(&[Value::Int(1), Value::Text("a".to_owned())]),
            Err(Error::TypeMismatch { .. })
        ));
    }

    fn schema() -> Vec<ColumnType> {
        vec![
            ColumnType::Int,
            ColumnType::Text,
            ColumnType::Bool,
            ColumnType::Float,
        ]
    }

    #[test]
    fn roundtrip_full_row() {
        let row = vec![
            Value::Int(42),
            Value::Text("hello".to_owned()),
            Value::Bool(true),
            Value::Float(3.5),
        ];
        let bytes = encode(&row, &schema()).unwrap();
        let back = decode(&bytes, &schema()).unwrap();
        assert_eq!(back, row);
    }

    #[test]
    fn roundtrip_with_nulls() {
        let row = vec![Value::Int(1), Value::Null, Value::Null, Value::Float(0.0)];
        let bytes = encode(&row, &schema()).unwrap();
        let back = decode(&bytes, &schema()).unwrap();
        assert_eq!(back, row);
    }

    #[test]
    fn enum_value_round_trips_ordinal_and_label() {
        // An enum stores its declaration-order ordinal alongside its label; both survive a
        // storage round-trip so comparison never needs the type's label list at read time.
        let row = vec![
            Value::Int(7),
            Value::Enum {
                ordinal: 2,
                label: "high".to_owned(),
            },
        ];
        let schema = [ColumnType::Int, ColumnType::Enum];
        let bytes = encode(&row, &schema).unwrap();
        let back = decode(&bytes, &schema).unwrap();
        assert_eq!(back, row);
    }

    #[test]
    fn enum_compares_by_ordinal_not_label_bytes() {
        use crate::executor::eval::compare;
        use std::cmp::Ordering;
        // 'low' (ordinal 0) precedes 'high' (ordinal 2) by declaration order, even though 'high'
        // sorts *before* 'low' byte-wise — proving the ordinal, not the label text, drives ordering.
        let low = Value::Enum {
            ordinal: 0,
            label: "low".to_owned(),
        };
        let high = Value::Enum {
            ordinal: 2,
            label: "high".to_owned(),
        };
        assert_eq!(compare(&low, &high), Ordering::Less);
        assert_eq!(compare(&high, &low), Ordering::Greater);
        assert_eq!(compare(&low, &low), Ordering::Equal);
        // Byte order would say the opposite — guard that we did not fall back to it.
        assert_eq!("high".cmp("low"), Ordering::Less);
    }

    #[test]
    fn decode_rejects_numeric_scale_past_max() {
        // A corrupt scale byte beyond MAX_SCALE must error, not build an unrepresentable
        // Decimal from untrusted bytes.
        let ty = ColumnType::Numeric {
            precision: 0,
            scale: 0,
        };
        let mut bad = vec![1u8]; // present tag
        bad.extend_from_slice(&0i128.to_le_bytes()); // mantissa
        bad.push(crate::numeric::MAX_SCALE + 1); // scale out of range
        assert!(matches!(
            decode(&bad, &[ty]),
            Err(Error::MalformedTuple { .. })
        ));
        // A scale exactly at the limit still decodes.
        let mut ok = vec![1u8];
        ok.extend_from_slice(&123i128.to_le_bytes());
        ok.push(crate::numeric::MAX_SCALE);
        assert!(decode(&ok, &[ty]).is_ok());
    }

    #[test]
    fn int_widens_into_float_column() {
        let row = vec![Value::Int(7)];
        let bytes = encode(&row, &[ColumnType::Float]).unwrap();
        let back = decode(&bytes, &[ColumnType::Float]).unwrap();
        assert_eq!(back, vec![Value::Float(7.0)]);
    }

    #[test]
    fn arity_mismatch_is_rejected() {
        let err = encode(&[Value::Int(1)], &schema())
            .expect_err("a row that does not match its schema must be rejected");
        assert!(matches!(err, Error::MalformedBatch { .. }), "{err}");
        // Row and schema both come from the same table definition, so reaching this is a bug in
        // the engine — not something to report to a client as a malformed statement.
        assert_eq!(err.sqlstate(), crate::error::INTERNAL_ERROR, "{err}");
    }

    #[test]
    fn type_mismatch_is_rejected() {
        // Text into a Bool column.
        let result = encode(&[Value::Text("x".to_owned())], &[ColumnType::Bool]);
        assert!(matches!(result, Err(Error::TypeMismatch { .. })));
    }

    #[test]
    fn truncated_tuple_is_malformed() {
        let bytes = encode(&[Value::Int(99)], &[ColumnType::Int]).unwrap();
        // Drop the last byte of the i64 payload.
        let result = decode(&bytes[..bytes.len() - 1], &[ColumnType::Int]);
        assert!(matches!(result, Err(Error::MalformedTuple { .. })));
    }

    #[test]
    fn roundtrip_temporal_and_uuid() {
        let schema = vec![
            ColumnType::Date,
            ColumnType::Time,
            ColumnType::Timestamp,
            ColumnType::TimestampTz,
            ColumnType::Uuid,
        ];
        let row = vec![
            Value::Date(19737),
            Value::Time(34_200_000_000),
            Value::Timestamp(1_705_311_000_000_000),
            Value::TimestampTz(-1),
            Value::Uuid([
                0x55, 0x0e, 0x84, 0x00, 0xe2, 0x9b, 0x41, 0xd4, 0xa7, 0x16, 0x44, 0x66, 0x55, 0x44,
                0x00, 0x00,
            ]),
        ];
        let bytes = encode(&row, &schema).unwrap();
        assert_eq!(decode(&bytes, &schema).unwrap(), row);
    }

    #[test]
    fn text_coerces_into_a_temporal_column_on_encode() {
        // A text value assigned to a DATE column is parsed at encode time and decodes as a Date.
        let bytes = encode(&[Value::Text("2024-01-15".to_owned())], &[ColumnType::Date]).unwrap();
        assert_eq!(
            decode(&bytes, &[ColumnType::Date]).unwrap(),
            vec![Value::Date(19737)]
        );
    }

    #[test]
    fn invalid_temporal_string_is_rejected() {
        let result = encode(&[Value::Text("nope".to_owned())], &[ColumnType::Date]);
        assert!(matches!(result, Err(Error::InvalidValue { .. })));
    }

    #[test]
    fn roundtrip_numeric_rescales_to_declared_scale() {
        use crate::numeric::Decimal;
        let schema = vec![ColumnType::Numeric {
            precision: 10,
            scale: 2,
        }];
        // '19.9' rescales to scale 2 (19.90) on store.
        let bytes = encode(&[Value::Text("19.9".to_owned())], &schema).unwrap();
        assert_eq!(
            decode(&bytes, &schema).unwrap(),
            vec![Value::Numeric(Decimal::parse("19.90").unwrap())]
        );
        // A NUMERIC value round-trips exactly.
        let bytes = encode(
            &[Value::Numeric(Decimal::parse("123.45").unwrap())],
            &schema,
        )
        .unwrap();
        assert_eq!(
            decode(&bytes, &schema).unwrap(),
            vec![Value::Numeric(Decimal::parse("123.45").unwrap())]
        );
    }

    #[test]
    fn roundtrip_jsonb_canonicalizes() {
        let schema = vec![ColumnType::Jsonb];
        // Unordered keys + whitespace normalize to canonical form on store.
        let bytes = encode(&[Value::Text(r#"{ "b":2, "a":1 }"#.to_owned())], &schema).unwrap();
        assert_eq!(
            decode(&bytes, &schema).unwrap(),
            vec![Value::Json(r#"{"a":1,"b":2}"#.to_owned())]
        );
        // A `json` value written to a `jsonb` column is stored as its canonical form.
        let bytes = encode(&[Value::JsonText(r#"{"k":1, "k":2}"#.to_owned())], &schema).unwrap();
        assert_eq!(
            decode(&bytes, &schema).unwrap(),
            vec![Value::Json(r#"{"k":2}"#.to_owned())]
        );
    }

    #[test]
    fn roundtrip_json_keeps_its_text() {
        let schema = vec![ColumnType::Json];
        for text in [
            r#" { "b":2, "a":1 } "#,
            r#"{"k":1,"k":2}"#,
            "1e400",
            "-0",
            r#""\u0000""#,
        ] {
            for value in [
                Value::Text(text.to_owned()),
                Value::JsonText(text.to_owned()),
            ] {
                let bytes = encode(&[value], &schema).unwrap();
                // The slot ends the row: its length counts the tag, then the text as given.
                let text_at = bytes.len() - text.len();
                assert_eq!(&bytes[text_at..], text.as_bytes());
                assert_eq!(bytes[text_at - 1], crate::json_text::TEXT_TAG);
                assert_eq!(
                    bytes[text_at - 5..text_at - 1],
                    u32::try_from(text.len() + 1).unwrap().to_le_bytes()
                );
                assert_eq!(
                    decode(&bytes, &schema).unwrap(),
                    vec![Value::JsonText(text.to_owned())]
                );
            }
        }
        // A `jsonb` value written to a `json` column keeps the text it shows.
        let bytes = encode(&[Value::Json(r#"{"a":1,"b":[1,2]}"#.to_owned())], &schema).unwrap();
        assert_eq!(
            decode(&bytes, &schema).unwrap(),
            vec![Value::JsonText(r#"{"a": 1, "b": [1, 2]}"#.to_owned())]
        );
    }

    #[test]
    fn json_stored_by_an_earlier_release_reads_as_it_did() {
        // An earlier release stored the canonical compact text, untagged, in both column types.
        let earlier = encode(
            &[Value::Json(r#"{"a":1,"b":[1,2]}"#.to_owned())],
            &[ColumnType::Jsonb],
        )
        .unwrap();
        assert_eq!(
            decode(&earlier, &[ColumnType::Json]).unwrap(),
            vec![Value::JsonText(r#"{"a": 1, "b": [1, 2]}"#.to_owned())]
        );
        // A `json` column retyped to `jsonb` without a rewrite reads its kept text as `jsonb`.
        let kept = encode(
            &[Value::Text(r#"{"b":1, "a":2}"#.to_owned())],
            &[ColumnType::Json],
        )
        .unwrap();
        assert_eq!(
            decode(&kept, &[ColumnType::Jsonb]).unwrap(),
            vec![Value::Json(r#"{"a":2,"b":1}"#.to_owned())]
        );
    }

    #[test]
    fn invalid_json_is_rejected() {
        let result = encode(&[Value::Text("not json".to_owned())], &[ColumnType::Json]);
        assert!(matches!(result, Err(Error::InvalidValue { .. })));
    }

    #[test]
    fn roundtrip_interval_from_text_literal() {
        use crate::interval::Interval;
        let schema = vec![ColumnType::Interval];
        let bytes = encode(&[Value::Text("1 day 02:00:00".to_owned())], &schema).unwrap();
        assert_eq!(
            decode(&bytes, &schema).unwrap(),
            vec![Value::Interval(Interval::parse("1 day 02:00:00").unwrap())]
        );
    }

    #[test]
    fn roundtrip_array_from_text_literal() {
        use nusadb_core::engine::ArrayElem;
        let schema = vec![ColumnType::Array(ArrayElem::Int)];
        let bytes = encode(&[Value::Text("{1,2,3}".to_owned())], &schema).unwrap();
        assert_eq!(
            decode(&bytes, &schema).unwrap(),
            vec![Value::Array(vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(3)
            ])]
        );
        // Empty array + a NULL element round-trip.
        let bytes = encode(&[Value::Text("{}".to_owned())], &schema).unwrap();
        assert_eq!(decode(&bytes, &schema).unwrap(), vec![Value::Array(vec![])]);
    }

    #[test]
    fn roundtrip_multidimensional_array() {
        use nusadb_core::engine::ArrayElem;
        let schema = vec![ColumnType::Array(ArrayElem::Int)];
        let grid = Value::Array(vec![
            Value::Array(vec![Value::Int(1), Value::Null]),
            Value::Array(vec![Value::Int(3), Value::Int(4)]),
        ]);
        // An ARRAY[[..],[..]] value nests through the encoder and back unchanged.
        let bytes = encode(std::slice::from_ref(&grid), &schema).unwrap();
        assert_eq!(decode(&bytes, &schema).unwrap(), vec![grid]);
        // The nested text form parses to the same value (and the same bytes).
        let from_text = encode(&[Value::Text("{{1,NULL},{3,4}}".to_owned())], &schema).unwrap();
        assert_eq!(from_text, bytes);
        // Three levels deep, with a quoted text leaf holding braces.
        let schema = vec![ColumnType::Array(ArrayElem::Text)];
        let deep = Value::Array(vec![Value::Array(vec![Value::Array(vec![Value::Text(
            "{a,b}".to_owned(),
        )])])]);
        let bytes = encode(std::slice::from_ref(&deep), &schema).unwrap();
        assert_eq!(decode(&bytes, &schema).unwrap(), vec![deep.clone()]);
        let from_text = encode(&[Value::Text(r#"{{{"{a,b}"}}}"#.to_owned())], &schema).unwrap();
        assert_eq!(decode(&from_text, &schema).unwrap(), vec![deep]);
        // A ragged text form is rejected, never stored jagged.
        let schema = vec![ColumnType::Array(ArrayElem::Int)];
        let ragged = encode(&[Value::Text("{{1,2},{3}}".to_owned())], &schema);
        assert!(matches!(ragged, Err(Error::InvalidValue { .. })));
        let mixed = encode(&[Value::Text("{{1,2},3}".to_owned())], &schema);
        assert!(matches!(mixed, Err(Error::InvalidValue { .. })));
    }

    #[test]
    fn array_depth_is_bounded_everywhere() {
        use nusadb_core::engine::ArrayElem;
        let schema = vec![ColumnType::Array(ArrayElem::Int)];
        // Exactly the limit parses, encodes and decodes.
        let six = format!("{}1{}", "{".repeat(6), "}".repeat(6));
        let bytes = encode(&[Value::Text(six)], &schema).unwrap();
        let mut v = decode(&bytes, &schema).unwrap().remove(0);
        let mut dims = 0;
        while let Value::Array(items) = v {
            dims += 1;
            v = items.into_iter().next().unwrap();
        }
        assert_eq!(dims, 6);
        // One past the limit is refused by the text parser with the depth reason (a typed
        // 54000-class error at the encoder), and a pathological literal never recurses deeper
        // than the limit regardless of length.
        let seven = format!("{}1{}", "{".repeat(7), "}".repeat(7));
        assert_eq!(
            parse_array_text_checked(&seven),
            Err(ArrayTextError::TooDeep(7))
        );
        assert!(matches!(
            encode(&[Value::Text(seven)], &schema),
            Err(Error::LimitExceeded(_))
        ));
        let huge = format!("{}1{}", "{".repeat(100_000), "}".repeat(100_000));
        assert_eq!(
            parse_array_text_checked(&huge),
            Err(ArrayTextError::TooDeep(7))
        );
        // A value built in memory past the limit is refused by the encoder too.
        let mut deep = Value::Int(1);
        for _ in 0..7 {
            deep = Value::Array(vec![deep]);
        }
        assert!(matches!(
            encode(&[deep], &schema),
            Err(Error::LimitExceeded(_))
        ));
        // Corrupt bytes nesting past the limit are malformed, not a stack overflow: an array of one
        // TAG_ARRAY element, repeated deeper than the limit.
        let mut corrupt = vec![TAG_PRESENT];
        for _ in 0..7 {
            corrupt.extend_from_slice(&1u32.to_le_bytes());
            corrupt.push(TAG_ARRAY);
        }
        corrupt.extend_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            decode(&corrupt, &schema),
            Err(Error::MalformedTuple { .. })
        ));
    }

    #[test]
    fn numeric_precision_overflow_is_rejected() {
        let schema = vec![ColumnType::Numeric {
            precision: 4,
            scale: 2,
        }];
        // 123.45 has 5 significant digits > precision 4: out of range (22003), not malformed text.
        let result = encode(&[Value::Text("123.45".to_owned())], &schema);
        assert!(matches!(result, Err(Error::NumericOutOfRange(_))));
        let err = result.expect_err("does not fit");
        assert_eq!(err.sqlstate(), "22003");
        // Text that is not a number at all stays an invalid representation.
        let malformed = encode(&[Value::Text("abc".to_owned())], &schema);
        assert!(matches!(malformed, Err(Error::InvalidValue { .. })));
    }

    #[test]
    fn bad_utf8_text_is_malformed() {
        // Manually construct a tuple with bad UTF-8 in the text payload.
        let mut bytes = vec![1u8]; // present
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&[0xff, 0xfe, 0xfd]); // invalid UTF-8
        let result = decode(&bytes, &[ColumnType::Text]);
        assert!(matches!(result, Err(Error::MalformedTuple { .. })));
    }

    #[test]
    fn decode_projected_skips_dropped_blobs_without_offset_drift() {
        use super::decode_projected;
        // Kept columns sit *after* dropped variable-length blobs (TEXT/BYTEA): if skipping a blob
        // advanced the cursor even one byte off, the kept scalars would decode garbage. Covers a
        // multi-byte-UTF-8 text, a raw byte string, a NULL blob, and an empty text.
        let schema = vec![
            ColumnType::Text,  // 0 dropped (multi-byte UTF-8)
            ColumnType::Int,   // 1 kept
            ColumnType::Bytes, // 2 dropped (raw bytes incl. 0x00/0xff)
            ColumnType::Text,  // 3 dropped (NULL)
            ColumnType::Bool,  // 4 kept
            ColumnType::Text,  // 5 dropped (empty string)
            ColumnType::Float, // 6 kept
        ];
        let full = vec![
            Value::Text("héllo→".to_owned()),
            Value::Int(42),
            Value::Bytes(vec![0x00, 0xff, 0x07, 0x41]),
            Value::Null,
            Value::Bool(true),
            Value::Text(String::new()),
            Value::Float(3.5),
        ];
        let bytes = encode(&full, &schema).unwrap();
        // Projecting every column must equal a full decode — proving the skip offsets are identical
        // to the decode offsets for every intervening blob.
        assert_eq!(
            decode_projected(&bytes, &schema, &[0, 1, 2, 3, 4, 5, 6]).unwrap(),
            full
        );
        assert_eq!(decode(&bytes, &schema).unwrap(), full);
        // Keep only the scalars that follow blobs: each blob must be skipped to the exact byte.
        assert_eq!(
            decode_projected(&bytes, &schema, &[1, 4, 6]).unwrap(),
            vec![Value::Int(42), Value::Bool(true), Value::Float(3.5)]
        );
        // A kept blob among dropped blobs still lands right.
        assert_eq!(
            decode_projected(&bytes, &schema, &[2, 6]).unwrap(),
            vec![
                Value::Bytes(vec![0x00, 0xff, 0x07, 0x41]),
                Value::Float(3.5)
            ]
        );
        // Dropping every column consumes the whole tuple cleanly.
        assert_eq!(
            decode_projected(&bytes, &schema, &[]).unwrap(),
            Vec::<Value>::new()
        );
    }

    #[test]
    fn decode_projected_skip_still_catches_a_malformed_dropped_blob() {
        use super::decode_projected;
        // A dropped TEXT column with invalid UTF-8 must still error (the skip validates identically
        // to a full decode), so a corrupt tuple is never silently read past.
        let mut bytes = vec![1u8]; // col 0 present
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&[0xff, 0xfe, 0xfd]); // invalid UTF-8
        bytes.push(1u8); // col 1 present
        bytes.extend_from_slice(&7i64.to_le_bytes());
        let schema = [ColumnType::Text, ColumnType::Int];
        // Even though column 0 is dropped, its bad UTF-8 is caught.
        assert!(matches!(
            decode_projected(&bytes, &schema, &[1]),
            Err(Error::MalformedTuple { .. })
        ));
    }
}
