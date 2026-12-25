//! Type rules: assignability, unification, and the per-operator type checks.
//!
//! Split verbatim out of `analyzer/mod.rs` (ADR 007). Siblings resolve via `use super::*`.
#![allow(clippy::wildcard_imports)]

use super::*;

// === Type rules ===========================================================

pub(super) fn check_assignable(column: &ColumnDef, value: &TypedExpr) -> Result<(), Error> {
    if assignable_value(column.ty, value) {
        Ok(())
    } else {
        Err(Error::TypeMismatch {
            context: format!("assignment to column `{}`", column.name),
            expected: column.ty,
            found: value.ty,
        })
    }
}

/// Whether `value` may be stored into a `target`-typed column: [`assignable_to_column`], except
/// that a `TEXT` value other than a quoted literal goes only into a text or vector column. A quoted
/// literal has no type until it meets the column and is read as the column's type; an expression of
/// type `TEXT` (a text column, `'a' || 'b'`, `'5'::text`, `COALESCE('5', '6')`) is text, and text
/// is assigned to no other type. A vector column still reads a text value as the vector it spells.
///
/// A number or boolean written as a bare literal is not stored as text either: a parameter sent
/// without a type is bound as the literal its text reads as (`007` as the integer 7), and storing
/// that literal's text form would silently change what was sent. It is refused, quoted or cast it
/// goes in.
pub(super) fn assignable_value(target: ColumnType, value: &TypedExpr) -> bool {
    let literal = matches!(value.kind, TypedExprKind::Literal(_));
    let typed_text = value.ty.physical() == ColumnType::Text
        && !matches!(target.physical(), ColumnType::Text | ColumnType::Vector(_))
        && !literal;
    let bare_literal_as_text = target.physical() == ColumnType::Text
        && matches!(
            value.kind,
            TypedExprKind::Literal(
                ast::Value::Int(_)
                    | ast::Value::Float(_)
                    | ast::Value::Numeric(_)
                    | ast::Value::Bool(_)
            )
        );
    !typed_text && !bare_literal_as_text && assignable_to_column(target, value.ty)
}

/// Whether a `source`-typed value may be stored into a `target`-typed column by `INSERT`, `UPDATE`,
/// `MERGE`, `ON CONFLICT DO UPDATE` or a column `DEFAULT`: [`assignable`], plus the assignment casts
/// a write performs that an expression context does not (a function argument, say). Those are the
/// reference's: a `DATE` into a timestamp column (midnight); a `NUMERIC` or `FLOAT` into an integer
/// column (rounded, range-checked); a timestamp into a `DATE` (its date) or a `TIME` (its time of
/// day); a `TIMESTAMPTZ` or `TIME` into a `TIMETZ` and a `TIMETZ` or `INTERVAL` into a `TIME`; a
/// `TIME` into an `INTERVAL`; an `INET` into a `CIDR` and back; and a value of any type into a text,
/// `VARCHAR` or `CHAR` column, as its text form (a `VARCHAR(n)` / `CHAR(n)` length is then checked
/// as for any text). The write converts the value in `row::adopt_column_type`. (A bit string of any
/// kind and width is already [`assignable`] to a bit column; its length is checked against the
/// column's width when the row is encoded.)
pub(super) fn assignable_to_column(target: ColumnType, source: ColumnType) -> bool {
    use ColumnType as T;
    assignable(target, source)
        // A vector of any dimension (a cast whose dimension only the value tells) is checked
        // against the column's when the row is encoded.
        || matches!((target, source), (T::Vector(_), T::Vector(0)))
        // Any value stores its text form in a text column (`row::adopt_column_type`).
        || target.physical() == T::Text
        || matches!(
            (target.physical(), source.physical()),
            (T::Timestamp | T::TimestampTz, T::Date)
                | (T::Int, T::Numeric { .. } | T::Float)
                | (T::Date, T::Timestamp | T::TimestampTz)
                | (T::Time, T::Timestamp | T::TimestampTz | T::TimeTz | T::Interval)
                | (T::TimeTz, T::TimestampTz | T::Time)
                | (T::Interval, T::Time)
                | (T::Inet, T::Cidr)
                | (T::Cidr, T::Inet)
        )
}

/// Whether a `source`-typed value may be stored into a `target`-typed column.
/// Identical types always assign; an integer additionally widens into a float; and a text value
/// coerces into a temporal / UUID column (parsed at encode time, implicit unknown-literal rule).
pub(super) fn assignable(target: ColumnType, source: ColumnType) -> bool {
    // `VARCHAR(n)`/`CHAR(n)` are TEXT for assignability — the declared length is enforced by the
    // desugared `CHECK`, not by the type rules. Normalize both sides so a text value assigns into a
    // character column (and a character column assigns wherever TEXT would).
    let target = target.physical();
    let source = source.physical();
    target == source
        // An exact INT or NUMERIC literal/value widens into a FLOAT column (the float's inexactness
        // is accepted at the call site). NUMERIC→FLOAT matters since a plain decimal literal now
        // types as NUMERIC, so `INSERT INTO t(float_col) VALUES (0.5)` must still assign.
        || (target == ColumnType::Float
            && matches!(source, ColumnType::Int | ColumnType::Numeric { .. }))
        || (source == ColumnType::Text && is_temporal_or_uuid(target))
        // TIMESTAMP ↔ TIMESTAMPTZ: an assignment cast in either direction, so the ubiquitous
        // `DEFAULT CURRENT_TIMESTAMP` (a `timestamptz`) fills a plain `timestamp` column. The two
        // differ by the session time zone: the conversion in `row::adopt_column_type` reads a
        // timestamp as the session zone's wall time, as the cast does.
        || matches!(
            (target, source),
            (ColumnType::Timestamp, ColumnType::TimestampTz)
                | (ColumnType::TimestampTz, ColumnType::Timestamp)
        )
        // NUMERIC accepts Int / Float / Text / any-scale Numeric, rescaled at encode time.
        || (matches!(target, ColumnType::Numeric { .. })
            && matches!(
                source,
                ColumnType::Int | ColumnType::Float | ColumnType::Text | ColumnType::Numeric { .. }
            ))
        // JSON accepts a text value (parsed + canonicalized at encode time).
        || (target == ColumnType::Json && source == ColumnType::Text)
        // The full-text types accept a text literal (parsed + canonicalized at encode time).
        || (matches!(target, ColumnType::Tsvector | ColumnType::Tsquery)
            && source == ColumnType::Text)
        // XML accepts a text literal (validated as well-formed at encode time).
        || (target == ColumnType::Xml && source == ColumnType::Text)
        // ARRAY accepts a `{...}` text literal (parsed at encode time).
        || (matches!(target, ColumnType::Array(_)) && source == ColumnType::Text)
        // INTERVAL accepts a text literal (parsed at encode time).
        || (target == ColumnType::Interval && source == ColumnType::Text)
        // VECTOR accepts a `[..]` text literal (parsed + dimension-checked at encode time).
        || (matches!(target, ColumnType::Vector(_)) && source == ColumnType::Text)
        // BYTEA accepts a `\x<hex>` text literal (parsed at encode time).
        || (target == ColumnType::Bytes && source == ColumnType::Text)
        // An ENUM column accepts a text value: the label is resolved to its declaration-order
        // ordinal on write (an unknown label is rejected there).
        || (target == ColumnType::Enum && source == ColumnType::Text)
        // A bit string of either kind assigns to either kind; the length rule of the target
        // (`BIT(n)` exactly n bits, `BIT VARYING(n)` at most n) is checked when the value is stored.
        || (is_bit_type(target) && is_bit_type(source))
}

pub(super) const fn is_numeric(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::SmallInt
            | ColumnType::Int
            | ColumnType::BigInt
            | ColumnType::Float
            | ColumnType::Numeric { .. }
    )
}

/// The type an expression carries for a value of declared type `ty`. The integer widths
/// (`SMALLINT`/`INT`/`BIGINT`) are preserved so their range is enforced in arithmetic and casts;
/// every other declared width (`VARCHAR(n)`/`CHAR(n)`/`REAL`/`JSONB`) collapses to
/// its physical type, which carries no runtime distinction. Use this wherever a column's or cast's
/// declared type becomes an expression type.
pub(super) const fn expr_type(ty: ColumnType) -> ColumnType {
    match ty {
        ColumnType::SmallInt | ColumnType::Int | ColumnType::BigInt => ty,
        other => other.physical(),
    }
}

/// The wider of two integer types under the reference engine's promotion rule (`SMALLINT` < `INT` < `BIGINT`): mixed
/// integer arithmetic takes the wider operand's type, so its overflow bound is the wider one.
pub(super) const fn wider_int(a: ColumnType, b: ColumnType) -> ColumnType {
    use ColumnType::{BigInt, Int, SmallInt};
    if matches!(a, BigInt) || matches!(b, BigInt) {
        BigInt
    } else if matches!(a, Int) || matches!(b, Int) {
        Int
    } else {
        SmallInt
    }
}

/// The common type two different date/time types promote to when they meet in a comparison or in
/// a result-unifying construct (`CASE`, `COALESCE`, `NULLIF`, `GREATEST`/`LEAST`, `IN`, `BETWEEN`,
/// set operations), or `None` when they have none.
///
/// The rule follows the implicit cast direction of the standard: `DATE` widens to `TIMESTAMP`
/// (midnight), and `DATE` or `TIMESTAMP` widens to `TIMESTAMPTZ` (the wall clock read in the
/// session time zone). The conversion is the ordinary cast, so it uses the same session zone as
/// an explicit `::timestamptz`.
pub(super) const fn temporal_common(a: ColumnType, b: ColumnType) -> Option<ColumnType> {
    use ColumnType::{Date, Timestamp, TimestampTz};
    match (a, b) {
        (Date, Timestamp) | (Timestamp, Date) => Some(Timestamp),
        (Date | Timestamp, TimestampTz) | (TimestampTz, Date | Timestamp) => Some(TimestampTz),
        _ => None,
    }
}

/// Promote `expr` to the date/time type `target` when [`temporal_common`] says it widens to it,
/// by wrapping it in the implicit cast (a bare `NULL` is simply re-typed). Any other expression is
/// returned unchanged, so this is safe to apply to every member of a unified construct.
pub(super) fn promote_temporal(expr: TypedExpr, target: ColumnType) -> TypedExpr {
    if expr.ty == target || temporal_common(expr.ty, target) != Some(target) {
        return expr;
    }
    if is_null_literal(&expr) {
        return TypedExpr { ty: target, ..expr };
    }
    TypedExpr {
        kind: TypedExprKind::Cast(Box::new(expr), false, false),
        ty: target,
    }
}

/// Promote both operands of a comparison-shaped pair to their common date/time type, when they are
/// two different date/time types that have one. Otherwise both are returned unchanged.
pub(super) fn promote_temporal_pair(left: TypedExpr, right: TypedExpr) -> (TypedExpr, TypedExpr) {
    match temporal_common(left.ty, right.ty) {
        Some(common) => (
            promote_temporal(left, common),
            promote_temporal(right, common),
        ),
        None => (left, right),
    }
}

/// Types whose value is parsed from a `TEXT` *literal* by the "unknown literal" coercion rule — the
/// temporal types, `UUID`, `MACADDR`, the network types, the bit strings, the ranges, and the
/// geometric types: everything with a canonical text form but no literal syntax of its own. A text
/// literal compared or assigned
/// against one of these is
/// re-typed as that type (parsed at evaluation, loud-rejecting a bad string), so e.g.
/// `WHERE mac = '08:00:2b:01:02:03'` and `INSERT ... VALUES ('08:00:2b:01:02:03')` work.
pub(super) const fn is_temporal_or_uuid(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::Date
            | ColumnType::Time
            | ColumnType::TimeTz
            | ColumnType::Timestamp
            | ColumnType::TimestampTz
            | ColumnType::Uuid
            | ColumnType::Macaddr
            | ColumnType::Macaddr8
            | ColumnType::Inet
            | ColumnType::Cidr
            | ColumnType::Bit(_)
            | ColumnType::VarBit(_)
            | ColumnType::Range(_)
            | ColumnType::Geometry(_)
    )
}

pub(super) fn is_bare_null(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Literal(ast::Value::Null) => true,
        // A parameter of a statement described without values, which nothing declared a type
        // for, takes its type from where it is used, as a NULL does.
        ast::Expr::Parameter(n) => super::describe_mode::untyped_parameter(*n),
        _ => false,
    }
}

pub(super) const fn is_null_literal(typed: &TypedExpr) -> bool {
    matches!(typed.kind, TypedExprKind::Literal(ast::Value::Null))
}
