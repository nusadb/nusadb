//! Query-parameter binding for the extended-query protocol.
//!
//! A prepared statement carries positional placeholders `$1`, `$2`, … (parsed
//! into [`ast::Expr::Parameter`]). [`bind_parameters`] decodes the client's
//! wire-format parameter values and substitutes each placeholder with the
//! corresponding literal *before* analysis, so the rest of the pipeline
//! (analyzer, planner, executor) sees an ordinary parameterless statement.
//!
//! Values arrive in text format (the same bytes a `DataRow` carries). A client that declares
//! each parameter's type (the `Parse` message's type tags) has it bound as exactly that type
//! ([`bind_parameters_typed`]); an undeclared parameter's type is inferred from its text:
//! integer, then float, then boolean, else text.

use crate::ast;
use crate::error::Error;

/// Substitute every `$n` placeholder in `stmt` with its bound value from
/// `params` (in wire text format; `None` = SQL `NULL`).
///
/// # Errors
/// [`Error::Unsupported`] if a referenced parameter has no bound value, or a
/// value is not valid UTF-8.
pub fn bind_parameters(
    stmt: ast::Statement,
    params: &[Option<Vec<u8>>],
) -> Result<ast::Statement, Error> {
    bind_parameters_typed(stmt, params, &[])
}

/// [`bind_parameters`] with the declared type tag of each parameter.
///
/// The tags are the wire protocol's one-byte column type tags, in placeholder order. A parameter
/// declared `TEXT` binds as text whatever its
/// value looks like, `INT` / `FLOAT` / `BOOL` as exactly that, and the other scalar types as a cast
/// of the value's text to the type, so it converts exactly as a written `CAST` would. `ARRAY` and
/// `VECTOR` values bind as text and convert where they are used. A parameter with no declared type
/// (tag `0x00`, or past the end of `types`) has its type inferred from its text.
///
/// # Errors
/// As [`bind_parameters`]; [`Error::InvalidParameterValue`] for an unknown type tag or a value
/// that is not valid for its declared `INT`, `FLOAT` or `BOOL` type.
pub fn bind_parameters_typed(
    mut stmt: ast::Statement,
    params: &[Option<Vec<u8>>],
    types: &[u8],
) -> Result<ast::Statement, Error> {
    let bound = params
        .iter()
        .enumerate()
        .map(|(i, p)| bind_param(i, p.as_deref(), types.get(i).copied().unwrap_or(0)))
        .collect::<Result<Vec<_>, _>>()?;
    substitute_stmt(&mut stmt, &bound)?;
    Ok(stmt)
}

/// The type a parameter declared with type tag `tag` (§9.2 of the wire protocol) takes.
///
/// That is the type its value is bound as when the statement is described without values, or
/// `None` for a tag that leaves the type to where the parameter is used (none, an array, a vector,
/// a range, a geometric value, or an unknown tag).
#[must_use]
pub const fn declared_type(tag: u8) -> Option<nusadb_core::ColumnType> {
    use nusadb_core::ColumnType as T;
    Some(match tag {
        0x01 => T::Bool,
        0x02 => T::Int,
        0x03 => T::Float,
        0x04 => T::Numeric {
            precision: 0,
            scale: 0,
        },
        0x05 => T::Text,
        0x06 => T::Bytes,
        0x07 => T::Date,
        0x08 => T::Time,
        0x09 => T::TimeTz,
        0x0A => T::Timestamp,
        0x0B => T::TimestampTz,
        0x0C => T::Interval,
        0x0D => T::Uuid,
        0x0E => T::Json,
        0x11 => T::Macaddr,
        0x12 => T::Inet,
        0x13 => T::Cidr,
        0x14 | 0x15 => T::VarBit(None),
        0x17 => T::Macaddr8,
        0x19 => T::Tsvector,
        0x1A => T::Tsquery,
        0x1B => T::Xml,
        _ => return None,
    })
}

/// One wire-format parameter as the expression that replaces its placeholder.
fn bind_param(index: usize, raw: Option<&[u8]>, tag: u8) -> Result<ast::Expr, Error> {
    use nusadb_core::ColumnType as T;
    let Some(bytes) = raw else {
        return Ok(ast::Expr::Literal(ast::Value::Null));
    };
    if tag == 0 {
        return decode_param(Some(bytes)).map(ast::Expr::Literal);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| {
        Error::InvalidParameterValue(format!("parameter ${} is not valid UTF-8", index + 1))
    })?;
    let invalid = |ty: &str| {
        Error::InvalidParameterValue(format!(
            "parameter ${} is declared {ty}, but its value {text:?} is not one",
            index + 1
        ))
    };
    let cast = |target: T| ast::Expr::Cast {
        expr: Box::new(ast::Expr::Literal(ast::Value::Text(text.to_owned()))),
        target,
        try_cast: false,
    };
    Ok(match tag {
        0x01 => ast::Expr::Literal(ast::Value::Bool(match text {
            "true" | "t" | "TRUE" => true,
            "false" | "f" | "FALSE" => false,
            _ => return Err(invalid("BOOL")),
        })),
        0x02 => ast::Expr::Literal(ast::Value::Int(text.parse().map_err(|_| invalid("INT"))?)),
        0x03 => ast::Expr::Literal(ast::Value::Float(
            text.parse().map_err(|_| invalid("FLOAT"))?,
        )),
        0x04 => cast(T::Numeric {
            precision: 0,
            scale: 0,
        }),
        0x05 | 0x0F | 0x10 | 0x80..=0xFF => ast::Expr::Literal(ast::Value::Text(text.to_owned())),
        0x06 => cast(T::Bytes),
        0x07 => cast(T::Date),
        0x08 => cast(T::Time),
        0x09 => cast(T::TimeTz),
        0x0A => cast(T::Timestamp),
        0x0B => cast(T::TimestampTz),
        0x0C => cast(T::Interval),
        0x0D => cast(T::Uuid),
        0x0E => cast(T::Json),
        0x11 => cast(T::Macaddr),
        0x12 => cast(T::Inet),
        0x13 => cast(T::Cidr),
        // A bit string's declared width is not in the tag: it binds unbounded.
        0x14 | 0x15 => cast(T::VarBit(None)),
        0x17 => cast(T::Macaddr8),
        0x19 => cast(T::Tsvector),
        0x1A => cast(T::Tsquery),
        0x1B => cast(T::Xml),
        // A range's or a geometric value's subtype is not in the tag: it is typed where it is used,
        // like an untagged parameter.
        0x16 | 0x18 => return decode_param(Some(bytes)).map(ast::Expr::Literal),
        other => {
            return Err(Error::InvalidParameterValue(format!(
                "parameter ${} has the unknown type tag 0x{other:02X}",
                index + 1
            )));
        },
    })
}

/// Substitute the positional parameters (`$1`..`$n`) in `stmt` with `values` (SQL-level `EXECUTE`,
/// ). Unlike [`bind_parameters`] (which decodes wire bytes), the values are already evaluated.
///
/// # Errors
/// Propagates substitution errors (e.g. a placeholder index outside `values`).
pub fn substitute_values(
    mut stmt: ast::Statement,
    values: &[ast::Value],
) -> Result<ast::Statement, Error> {
    let literals: Vec<ast::Expr> = values.iter().cloned().map(ast::Expr::Literal).collect();
    substitute_stmt(&mut stmt, &literals)?;
    Ok(stmt)
}

thread_local! {
    /// The parameter names [`substitute_named_values`] or [`substitute_param_exprs`] binds, each
    /// with its index into the values; empty outside them.
    static NAMED: std::cell::RefCell<Vec<(String, usize)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// [`substitute_values`] that also binds each unqualified identifier `names` lists to a value.
///
/// Each name binds to the value at its index: a routine body's reference to a parameter by name.
/// Only the names given are bound, so a caller passes those that are not a column the statement
/// reads (a column wins over a parameter of the same name).
///
/// # Errors
/// As [`substitute_values`].
pub fn substitute_named_values(
    mut stmt: ast::Statement,
    values: &[ast::Value],
    names: &[(String, usize)],
) -> Result<ast::Statement, Error> {
    /// Clears the names again, also when substitution fails.
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            NAMED.with(|named| named.borrow_mut().clear());
        }
    }
    NAMED.with(|named| *named.borrow_mut() = names.to_vec());
    let _clear = Clear;
    let literals: Vec<ast::Expr> = values.iter().cloned().map(ast::Expr::Literal).collect();
    substitute_stmt(&mut stmt, &literals)?;
    Ok(stmt)
}

/// The value index an unqualified identifier binds to under [`substitute_named_values`], or
/// under [`substitute_param_exprs`] outside the subqueries of the body.
fn named_parameter(name: &str) -> Option<usize> {
    if IN_SUBQUERY.get() {
        return None;
    }
    NAMED.with(|named| {
        let named = named.borrow();
        named
            .iter()
            .find(|(bound, _)| bound == name)
            .map(|(_, index)| *index)
    })
}

/// Decode one wire-format parameter into a literal value (type inferred from the
/// text). `None` is SQL `NULL`.
fn decode_param(raw: Option<&[u8]>) -> Result<ast::Value, Error> {
    let Some(bytes) = raw else {
        return Ok(ast::Value::Null);
    };
    let text = std::str::from_utf8(bytes).map_err(|_| {
        Error::InvalidParameterValue("parameter value is not valid UTF-8".to_owned())
    })?;
    if let Ok(i) = text.parse::<i64>() {
        return Ok(ast::Value::Int(i));
    }
    if let Ok(f) = text.parse::<f64>() {
        return Ok(ast::Value::Float(f));
    }
    Ok(match text {
        "true" | "t" | "TRUE" => ast::Value::Bool(true),
        "false" | "f" | "FALSE" => ast::Value::Bool(false),
        other => ast::Value::Text(other.to_owned()),
    })
}

/// The number of positional parameters (`$1`..`$n`) a statement references — the highest
/// placeholder index + 1, or 0 if it has none.
///
/// Used by the extended-query `Describe(Statement)` path to report an accurate
/// `ParameterDescription` count instead of hard-coding 0. Mirrors the expression coverage
/// of [`bind_parameters`] (it walks the same nodes that binding substitutes).
#[must_use]
pub fn parameter_count(stmt: &ast::Statement) -> usize {
    let mut max = 0usize; // exclusive upper bound: highest (placeholder index + 1) seen
    count_stmt(stmt, &mut max);
    max
}

fn count_stmt(stmt: &ast::Statement, max: &mut usize) {
    crate::stack::grow_if_short(move || count_stmt_step(stmt, max));
}

/// [`count_stmt`], with the stack to go on with.
fn count_stmt_step(stmt: &ast::Statement, max: &mut usize) {
    match stmt {
        ast::Statement::Select(select) => count_select(select, max),
        ast::Statement::SetOperation(set) => {
            count_set_body(&set.body, max);
            count_row_count(set.limit_param, max);
        },
        ast::Statement::Insert(insert) => {
            match &insert.source {
                ast::InsertSource::Values(rows) => {
                    for row in rows {
                        // A `None` cell is an explicit `DEFAULT`: it carries no placeholder.
                        for expr in row.iter().flatten() {
                            count_expr(expr, max);
                        }
                    }
                },
                ast::InsertSource::Select(select) => count_select(select, max),
                ast::InsertSource::DefaultValues => {},
            }
            if let Some(ast::OnConflict {
                action:
                    ast::ConflictAction::DoUpdate {
                        assignments,
                        filter,
                    },
                ..
            }) = &insert.on_conflict
            {
                for assignment in assignments {
                    if let Some(value) = &assignment.value {
                        count_expr(value, max);
                    }
                }
                count_opt(filter.as_ref(), max);
            }
            count_returning(&insert.returning, max);
        },
        ast::Statement::Update(update) => {
            for assignment in &update.assignments {
                if let Some(value) = &assignment.value {
                    count_expr(value, max);
                }
            }
            count_from(update.from.as_ref(), max);
            count_opt(update.filter.as_ref(), max);
            count_returning(&update.returning, max);
        },
        ast::Statement::Delete(delete) => {
            count_from(delete.using.as_ref(), max);
            count_opt(delete.filter.as_ref(), max);
            count_returning(&delete.returning, max);
        },
        ast::Statement::Merge(merge) => count_merge(merge, max),
        ast::Statement::Explain(inner, _) => count_stmt(inner, max),
        ast::Statement::DeclareCursor(declare) => count_select(&declare.query, max),
        // A nested `CALL`'s arguments may reference the enclosing procedure's `$n`.
        ast::Statement::Call(call) => {
            for arg in &call.args {
                count_expr(arg, max);
            }
        },
        _ => {},
    }
}

fn count_merge(merge: &ast::Merge, max: &mut usize) {
    count_expr(&merge.on, max);
    for when in &merge.whens {
        match when {
            ast::MergeWhen::Matched { pred, action }
            | ast::MergeWhen::NotMatchedBySource { pred, action } => {
                count_opt(pred.as_ref(), max);
                if let ast::MatchedAction::Update { assignments } = action {
                    for assignment in assignments {
                        if let Some(value) = &assignment.value {
                            count_expr(value, max);
                        }
                    }
                }
            },
            ast::MergeWhen::NotMatched { pred, insert } => {
                count_opt(pred.as_ref(), max);
                for value in &insert.values {
                    count_expr(value, max);
                }
            },
        }
    }
}

fn count_set_body(body: &ast::SelectBody, max: &mut usize) {
    crate::stack::grow_if_short(move || count_set_body_step(body, max));
}

/// [`count_set_body`], with the stack to go on with.
fn count_set_body_step(body: &ast::SelectBody, max: &mut usize) {
    match body {
        ast::SelectBody::Select(select) => count_select(select, max),
        ast::SelectBody::SetOp { left, right, .. } => {
            count_set_body(left, max);
            count_set_body(right, max);
        },
    }
}

fn count_select(select: &ast::Select, max: &mut usize) {
    for cte in &select.with {
        match &cte.body {
            ast::CteBody::Query(q) => count_set_body(q, max),
            ast::CteBody::Modifying(stmt) => count_stmt(stmt, max),
        }
    }
    if let Some(ast::Distinct::On(exprs)) = &select.distinct {
        for expr in exprs {
            count_expr(expr, max);
        }
    }
    for item in &select.projection {
        if let ast::SelectItem::Expr { expr, .. } = item {
            count_expr(expr, max);
        }
    }
    count_from(select.from.as_ref(), max);
    count_opt(select.filter.as_ref(), max);
    count_group_by(&select.group_by, max);
    count_opt(select.having.as_ref(), max);
    for order in &select.order_by {
        count_expr(&order.expr, max);
    }
    count_row_count(select.limit_param, max);
    count_row_count(select.offset_param, max);
}

/// Count the parameter a `LIMIT $n` or `OFFSET $n` takes its count from.
fn count_row_count(param: Option<usize>, max: &mut usize) {
    if let Some(n) = param {
        *max = (*max).max(n + 1);
    }
}

/// Put the value bound to the parameter of a `LIMIT $n` or `OFFSET $n` (`clause`) in `count`: a
/// non-negative integer, or `NULL`, which sets no limit (no rows skipped). A negative count is
/// refused as it is written in the statement would be, and a value that is not an integer with
/// `22P02`.
fn bind_row_count(
    count: &mut Option<u64>,
    param: &mut Option<usize>,
    params: &[ast::Expr],
    clause: &str,
) -> Result<(), Error> {
    let Some(n) = *param else {
        return Ok(());
    };
    // Reading names as positions leaves a count from a position as it is.
    if QUALIFIER.with(|qualifier| qualifier.borrow().is_some()) {
        return Ok(());
    }
    let value = params
        .get(n)
        .ok_or_else(|| Error::UndefinedParameter(format!("parameter ${} was not bound", n + 1)))?;
    let text = match value {
        ast::Expr::Literal(ast::Value::Null) => None,
        ast::Expr::Literal(ast::Value::Int(i)) => Some(i.to_string()),
        ast::Expr::Literal(ast::Value::Text(s)) => Some(s.trim().to_owned()),
        ast::Expr::Cast { expr, .. } => match &**expr {
            ast::Expr::Literal(ast::Value::Text(s)) => Some(s.trim().to_owned()),
            ast::Expr::Literal(ast::Value::Int(i)) => Some(i.to_string()),
            _ => Some(String::new()),
        },
        _ => Some(String::new()),
    };
    *count = match text {
        None => None,
        Some(text) => {
            let value = text.parse::<i64>().map_err(|_| Error::Coded {
                message: format!(
                    "invalid input syntax for type bigint: \"{text}\" (the {clause} count)"
                ),
                sqlstate: "22P02",
            })?;
            let value = u64::try_from(value).map_err(|_| Error::Coded {
                message: format!("{clause} must not be negative"),
                sqlstate: if clause == "OFFSET" { "2201X" } else { "2201W" },
            })?;
            Some(value)
        },
    };
    *param = None;
    Ok(())
}

fn count_table_ref(table: &ast::TableRef, max: &mut usize) {
    if let Some(subquery) = &table.subquery {
        count_select(subquery, max);
    }
    if let Some(values) = &table.values {
        for cell in values.iter().flatten() {
            count_expr(cell, max);
        }
    }
    if let Some(set_op) = &table.set_op {
        count_set_body(&set_op.body, max);
    }
}

fn count_from(from: Option<&ast::FromClause>, max: &mut usize) {
    if let Some(from) = from {
        count_table_ref(&from.base, max);
        for join in &from.joins {
            count_table_ref(&join.table, max);
            if let ast::JoinCondition::On(expr) = &join.condition {
                count_expr(expr, max);
            }
        }
    }
}

fn count_group_by(group_by: &ast::GroupBy, max: &mut usize) {
    match group_by {
        ast::GroupBy::Expressions(keys) => {
            for key in keys {
                count_expr(key, max);
            }
        },
        ast::GroupBy::Rollup(sets)
        | ast::GroupBy::Cube(sets)
        | ast::GroupBy::GroupingSets(sets) => {
            for group in sets {
                for expr in group {
                    count_expr(expr, max);
                }
            }
        },
    }
}

fn count_returning(items: &[ast::SelectItem], max: &mut usize) {
    for item in items {
        if let ast::SelectItem::Expr { expr, .. } = item {
            count_expr(expr, max);
        }
    }
}

fn count_opt(expr: Option<&ast::Expr>, max: &mut usize) {
    if let Some(e) = expr {
        count_expr(e, max);
    }
}

fn count_expr(expr: &ast::Expr, max: &mut usize) {
    crate::stack::grow_if_short(move || count_expr_step(expr, max));
}

/// [`count_expr`], with the stack to go on with.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-expression-variant walker; length tracks the AST"
)]
fn count_expr_step(expr: &ast::Expr, max: &mut usize) {
    match expr {
        ast::Expr::Parameter(n) => *max = (*max).max(n + 1),
        ast::Expr::Literal(_)
        | ast::Expr::Column(_)
        | ast::Expr::QualifiedColumn { .. }
        | ast::Expr::Spliced(_) => {},
        ast::Expr::Binary { left, right, .. } | ast::Expr::IsDistinctFrom { left, right, .. } => {
            count_expr(left, max);
            count_expr(right, max);
        },
        ast::Expr::Unary { expr, .. }
        | ast::Expr::IsNull { expr, .. }
        | ast::Expr::IsJson { operand: expr, .. }
        | ast::Expr::IsBool { expr, .. }
        | ast::Expr::Cast { expr, .. } => count_expr(expr, max),
        ast::Expr::InList { expr, list, .. } => {
            count_expr(expr, max);
            for item in list {
                count_expr(item, max);
            }
        },
        ast::Expr::Between {
            expr, low, high, ..
        } => {
            count_expr(expr, max);
            count_expr(low, max);
            count_expr(high, max);
        },
        ast::Expr::Overlaps { s1, e1, s2, e2 } => {
            count_expr(s1, max);
            count_expr(e1, max);
            count_expr(s2, max);
            count_expr(e2, max);
        },
        ast::Expr::Like { expr, pattern, .. }
        | ast::Expr::SimilarTo { expr, pattern, .. }
        | ast::Expr::RegexMatch { expr, pattern, .. } => {
            count_expr(expr, max);
            count_expr(pattern, max);
        },
        ast::Expr::Case {
            operand,
            branches,
            default,
        } => {
            count_opt(operand.as_deref(), max);
            for branch in branches {
                count_expr(&branch.when, max);
                count_expr(&branch.then, max);
            }
            count_opt(default.as_deref(), max);
        },
        ast::Expr::Coalesce(args)
        | ast::Expr::ScalarFunction { args, .. }
        | ast::Expr::FunctionCall { args, .. }
        | ast::Expr::SetReturning { args, .. } => {
            for arg in args {
                count_expr(arg, max);
            }
        },
        ast::Expr::Aggregate {
            arg,
            filter,
            separator,
            arg2,
            order_by,
            ..
        } => {
            count_opt(arg.as_deref(), max);
            count_opt(arg2.as_deref(), max);
            count_opt(separator.as_deref(), max);
            for order in order_by {
                count_expr(&order.expr, max);
            }
            count_opt(filter.as_deref(), max);
        },
        ast::Expr::Encrypt { value, key } | ast::Expr::Decrypt { value, key } => {
            count_expr(value, max);
            count_expr(key, max);
        },
        ast::Expr::ScalarSubquery(select)
        | ast::Expr::Exists {
            subquery: select, ..
        } => {
            count_select(select, max);
        },
        ast::Expr::InSubquery { expr, subquery, .. }
        | ast::Expr::QuantifiedComparison { expr, subquery, .. } => {
            count_expr(expr, max);
            count_select(subquery, max);
        },
        ast::Expr::QuantifiedArray { expr, array, .. } => {
            count_expr(expr, max);
            count_expr(array, max);
        },
        ast::Expr::Row(items) | ast::Expr::ArrayLiteral(items) => {
            for item in items {
                count_expr(item, max);
            }
        },
        ast::Expr::Subscript { base, index } => {
            count_expr(base, max);
            count_expr(index, max);
        },
        ast::Expr::FieldAccess { base: inner, .. }
        | ast::Expr::AllFields(inner)
        | ast::Expr::CastNamed { expr: inner, .. } => {
            count_expr(inner, max);
        },
        ast::Expr::ArraySlice { base, lower, upper } => {
            count_expr(base, max);
            for bound in [lower, upper].into_iter().flatten() {
                count_expr(bound, max);
            }
        },
        ast::Expr::WindowFunction(wf) => {
            for arg in &wf.args {
                count_expr(arg, max);
            }
            for p in &wf.partition {
                count_expr(p, max);
            }
            for o in &wf.order {
                count_expr(&o.expr, max);
            }
            if let Some(filter) = &wf.filter {
                count_expr(filter, max);
            }
            count_window_frame(wf.frame.as_ref(), max);
        },
        ast::Expr::WithinGroup(wg) => {
            for arg in &wg.args {
                count_expr(arg, max);
            }
            for o in &wg.order_by {
                count_expr(&o.expr, max);
            }
        },
    }
}

fn count_window_frame(frame: Option<&ast::WindowFrame>, max: &mut usize) {
    let Some(frame) = frame else { return };
    count_frame_bound(&frame.start, max);
    if let Some(end) = &frame.end {
        count_frame_bound(end, max);
    }
}

fn count_frame_bound(bound: &ast::WindowFrameBound, max: &mut usize) {
    match bound {
        ast::WindowFrameBound::Preceding(e) | ast::WindowFrameBound::Following(e) => {
            count_expr(e, max);
        },
        ast::WindowFrameBound::UnboundedPreceding
        | ast::WindowFrameBound::CurrentRow
        | ast::WindowFrameBound::UnboundedFollowing => {},
    }
}

/// Replace each parameter reference in `expr`, the body of a SQL function, with the argument of the
/// call, as the function is inlined or its body run. A parameter is referenced by position as `$n`
/// (`args[n-1]`, parsed to [`ast::Expr::Parameter`]) or by name, as an unqualified identifier that
/// is the `i`-th of `param_names` (`args[i]`). A qualified identifier (`t.x`) is not a parameter
/// here (one qualified with the function's own name is read as `$n` first, see
/// [`qualified_parameters`]).
///
/// A reference by position is replaced everywhere, also inside the subqueries, common table
/// expressions and derived tables of the body at any depth. A reference by name is replaced
/// outside them only: inside one, a column of a table the body reads wins over a parameter of the
/// same name, which the analyzer decides (`crate::analyzer::BodyParams`), so the name is left
/// there. Unlike [`substitute_values`], this splices whole argument expressions. An argument in
/// place of a whole `ORDER BY`, `GROUP BY` or `DISTINCT ON` key is wrapped so that it is read as a
/// value, not as the position of an output column or as a constant key (see [`value_key`]), and so
/// is a parameter's name that is such a key outside the subqueries.
///
/// # Errors
/// [`Error::UndefinedParameter`] for a reference with no argument, and the errors of a `LIMIT` or
/// `OFFSET` that takes its count from a parameter whose argument is not an integer constant.
pub(crate) fn substitute_param_exprs(
    expr: &mut ast::Expr,
    args: &[ast::Expr],
    param_names: &[String],
) -> Result<(), Error> {
    in_body_mode(None, param_names, || substitute_expr(expr, args))
}

/// [`substitute_param_exprs`] over the body `select` of a SQL function that is a query: its own
/// clauses are outside its subqueries.
///
/// # Errors
/// As [`substitute_param_exprs`].
pub(crate) fn substitute_param_select(
    select: &mut ast::Select,
    args: &[ast::Expr],
    param_names: &[String],
) -> Result<(), Error> {
    in_body_mode(None, param_names, || substitute_select(select, args))
}

/// [`substitute_param_exprs`], with `nested` in place of `args` inside the subqueries of `expr`:
/// an inlined body reads an argument there with the names of the call made explicit.
pub(crate) fn substitute_param_exprs_in(
    expr: &mut ast::Expr,
    args: &[ast::Expr],
    nested: Option<&[ast::Expr]>,
    param_names: &[String],
) -> Result<(), Error> {
    in_body_mode(nested, param_names, || substitute_expr(expr, args))
}

/// Run `substitute` with the names `param_names` bound as the parameters of a SQL function body
/// (to the values it is given, or to `nested` inside a subquery), then put back what was bound before, also
/// when substitution fails.
fn in_body_mode(
    nested: Option<&[ast::Expr]>,
    param_names: &[String],
    substitute: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    /// Puts back the names, modes and subquery arguments in place before.
    struct Restore(Vec<(String, usize)>, bool, bool, Option<Vec<ast::Expr>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            NAMED.with(|named| *named.borrow_mut() = std::mem::take(&mut self.0));
            KEYS_AS_VALUES.set(self.1);
            IN_SUBQUERY.set(self.2);
            SUBQUERY_ARGS.with(|nested| *nested.borrow_mut() = self.3.take());
        }
    }
    let names = param_names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.clone(), index))
        .collect();
    let _restore = Restore(
        NAMED.with(|named| std::mem::replace(&mut *named.borrow_mut(), names)),
        KEYS_AS_VALUES.replace(true),
        IN_SUBQUERY.replace(false),
        SUBQUERY_ARGS.with(|args| args.replace(nested.map(<[ast::Expr]>::to_vec))),
    );
    substitute()
}

/// Read each identifier in `select`, the body of the SQL function `function`, that is qualified
/// with the function's name and names one of its parameters (`function.x`) as that parameter's
/// position (`$n`), outside the subqueries of the body, where the body has no relation of its own.
/// Inside a subquery a relation or an alias of the function's name may be in scope, so the name is
/// left to the analyzer there, which reads it as the parameter only when none is
/// (`crate::analyzer::BodyParams`).
///
/// # Errors
/// [`Error::UndefinedParameter`] for a position past the last parameter.
pub(crate) fn qualified_parameters(
    select: &mut ast::Select,
    function: &str,
    param_names: &[String],
) -> Result<(), Error> {
    /// Puts back what was in force before, also when the walk fails.
    struct Restore(
        Vec<(String, usize)>,
        bool,
        bool,
        Option<(String, Vec<String>)>,
    );
    impl Drop for Restore {
        fn drop(&mut self) {
            NAMED.with(|named| *named.borrow_mut() = std::mem::take(&mut self.0));
            KEYS_AS_VALUES.set(self.1);
            IN_SUBQUERY.set(self.2);
            QUALIFIER.with(|qualifier| *qualifier.borrow_mut() = self.3.take());
        }
    }
    let _restore = Restore(
        NAMED.with(|named| std::mem::take(&mut *named.borrow_mut())),
        KEYS_AS_VALUES.replace(false),
        IN_SUBQUERY.replace(false),
        QUALIFIER
            .with(|qualifier| qualifier.replace(Some((function.to_owned(), param_names.to_vec())))),
    );
    // Each position stands for itself, so the walk changes nothing else.
    let positions: Vec<ast::Expr> = (0..param_names.len()).map(ast::Expr::Parameter).collect();
    substitute_select(select, &positions)
}

/// The position [`qualified_parameters`] reads `table.column` as, if it is one.
fn qualified_parameter(table: &str, column: &str) -> Option<usize> {
    QUALIFIER.with(|qualifier| {
        let qualifier = qualifier.borrow();
        let (function, names) = qualifier.as_ref()?;
        if function != table {
            return None;
        }
        names.iter().position(|name| name == column)
    })
}

thread_local! {
    /// Whether [`substitute_select`] wraps an argument put in place of a whole sort, grouping or
    /// `DISTINCT ON` key with [`value_key`]: set by [`substitute_param_exprs`] only.
    static KEYS_AS_VALUES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The arguments [`substitute_param_exprs_in`] puts inside a subquery, when they differ from
    /// those outside it.
    static SUBQUERY_ARGS: std::cell::RefCell<Option<Vec<ast::Expr>>> =
        const { std::cell::RefCell::new(None) };
    /// Whether the body of a SQL function is being substituted inside one of its subqueries,
    /// where a parameter's name is left to the analyzer (see [`substitute_param_exprs`]).
    static IN_SUBQUERY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The function and its parameter names while [`qualified_parameters`] runs.
    static QUALIFIER: std::cell::RefCell<Option<(String, Vec<String>)>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `substitute` on a subquery, a common table expression or a derived table with the values
/// its parameters take. In the body of a SQL function that is those given to
/// [`substitute_param_exprs_in`] for subqueries, and a parameter's name is left as it is; anywhere
/// else it is `params`, and names bind as outside.
fn in_subquery(
    params: &[ast::Expr],
    substitute: impl FnOnce(&[ast::Expr]) -> Result<(), Error>,
) -> Result<(), Error> {
    let qualifying = QUALIFIER.with(|qualifier| qualifier.borrow().is_some());
    if !KEYS_AS_VALUES.get() && !qualifying {
        return substitute(params);
    }
    let outside = IN_SUBQUERY.replace(true);
    let result = match SUBQUERY_ARGS.with(|nested| nested.borrow().clone()) {
        Some(nested) => substitute(&nested),
        None => substitute(params),
    };
    IN_SUBQUERY.set(outside);
    result
}

/// Substitute a whole `ORDER BY`, `GROUP BY` or `DISTINCT ON` key, as [`substitute_expr`] does. A
/// key that is a parameter of a SQL function (see [`substitute_param_exprs`]) is wrapped by
/// [`value_key`].
fn substitute_key(key: &mut ast::Expr, params: &[ast::Expr]) -> Result<(), Error> {
    // Inside a subquery of a body a name is left to the analyzer, where a column of the same name
    // wins: only a position is surely a parameter there.
    let is_parameter = match key {
        ast::Expr::Parameter(_) => true,
        ast::Expr::Column(name) => !IN_SUBQUERY.get() && is_bound_name(name),
        _ => false,
    };
    substitute_expr(key, params)?;
    if is_parameter && KEYS_AS_VALUES.get() {
        let arg = std::mem::replace(key, ast::Expr::Literal(ast::Value::Null));
        *key = value_key(arg);
    }
    Ok(())
}

/// Whether `name` is one of the names bound to a value.
fn is_bound_name(name: &str) -> bool {
    NAMED.with(|named| named.borrow().iter().any(|(bound, _)| bound == name))
}

/// The argument `arg` as a key that is read as its value. An integer constant alone would be read
/// as the position of an output column, and another constant is refused as a grouping key; a
/// parameter of a function is neither, so its argument is wrapped in a one-argument `COALESCE`
/// (a `NULL` is given the type `TEXT` first). It orders or groups the rows the same.
fn value_key(arg: ast::Expr) -> ast::Expr {
    let arg = match arg {
        ast::Expr::Literal(ast::Value::Null) => ast::Expr::Cast {
            expr: Box::new(arg),
            target: nusadb_core::ColumnType::Text,
            try_cast: false,
        },
        other => other,
    };
    ast::Expr::Coalesce(vec![arg])
}

fn substitute_stmt(stmt: &mut ast::Statement, params: &[ast::Expr]) -> Result<(), Error> {
    crate::stack::grow_if_short(move || substitute_stmt_step(stmt, params))
}

/// [`substitute_stmt`], with the stack to go on with.
fn substitute_stmt_step(stmt: &mut ast::Statement, params: &[ast::Expr]) -> Result<(), Error> {
    match stmt {
        ast::Statement::Select(select) => substitute_select(select, params),
        ast::Statement::SetOperation(set) => {
            substitute_set_body(&mut set.body, params)?;
            bind_row_count(&mut set.limit, &mut set.limit_param, params, "LIMIT")
        },
        ast::Statement::Insert(insert) => {
            match &mut insert.source {
                ast::InsertSource::Values(rows) => {
                    for row in rows.iter_mut() {
                        // A `None` cell is an explicit `DEFAULT` — no placeholder to substitute.
                        for expr in row.iter_mut().flatten() {
                            substitute_expr(expr, params)?;
                        }
                    }
                },
                ast::InsertSource::Select(select) => substitute_select(select, params)?,
                ast::InsertSource::DefaultValues => {},
            }
            if let Some(ast::OnConflict {
                action:
                    ast::ConflictAction::DoUpdate {
                        assignments,
                        filter,
                    },
                ..
            }) = &mut insert.on_conflict
            {
                for assignment in assignments {
                    if let Some(value) = &mut assignment.value {
                        substitute_expr(value, params)?;
                    }
                }
                substitute_opt(filter.as_mut(), params)?;
            }
            substitute_returning(&mut insert.returning, params)
        },
        ast::Statement::Update(update) => {
            for assignment in &mut update.assignments {
                if let Some(value) = &mut assignment.value {
                    substitute_expr(value, params)?;
                }
            }
            substitute_from(update.from.as_mut(), params)?;
            substitute_opt(update.filter.as_mut(), params)?;
            substitute_returning(&mut update.returning, params)
        },
        ast::Statement::Delete(delete) => {
            substitute_from(delete.using.as_mut(), params)?;
            substitute_opt(delete.filter.as_mut(), params)?;
            substitute_returning(&mut delete.returning, params)
        },
        ast::Statement::Merge(merge) => substitute_merge(merge, params),
        ast::Statement::Explain(inner, _) => substitute_stmt(inner, params),
        // A cursor's query is bound now, so the values are fixed when it is declared.
        ast::Statement::DeclareCursor(declare) => substitute_select(&mut declare.query, params),
        // A nested `CALL`'s arguments may reference the enclosing procedure's `$n`.
        ast::Statement::Call(call) => {
            for arg in &mut call.args {
                substitute_expr(arg, params)?;
            }
            Ok(())
        },
        // Statements without value expressions cannot carry parameters.
        _ => Ok(()),
    }
}

fn substitute_merge(merge: &mut ast::Merge, params: &[ast::Expr]) -> Result<(), Error> {
    substitute_expr(&mut merge.on, params)?;
    for when in &mut merge.whens {
        match when {
            ast::MergeWhen::Matched { pred, action }
            | ast::MergeWhen::NotMatchedBySource { pred, action } => {
                substitute_opt(pred.as_mut(), params)?;
                if let ast::MatchedAction::Update { assignments } = action {
                    for assignment in assignments {
                        if let Some(value) = &mut assignment.value {
                            substitute_expr(value, params)?;
                        }
                    }
                }
            },
            ast::MergeWhen::NotMatched { pred, insert } => {
                substitute_opt(pred.as_mut(), params)?;
                for value in &mut insert.values {
                    substitute_expr(value, params)?;
                }
            },
        }
    }
    Ok(())
}

fn substitute_set_body(body: &mut ast::SelectBody, params: &[ast::Expr]) -> Result<(), Error> {
    crate::stack::grow_if_short(move || substitute_set_body_step(body, params))
}

/// [`substitute_set_body`], with the stack to go on with.
fn substitute_set_body_step(body: &mut ast::SelectBody, params: &[ast::Expr]) -> Result<(), Error> {
    match body {
        ast::SelectBody::Select(select) => substitute_select(select, params),
        ast::SelectBody::SetOp { left, right, .. } => {
            substitute_set_body(left, params)?;
            substitute_set_body(right, params)
        },
    }
}

fn substitute_select(select: &mut ast::Select, params: &[ast::Expr]) -> Result<(), Error> {
    for cte in &mut select.with {
        match &mut cte.body {
            ast::CteBody::Query(q) => in_subquery(params, |params| substitute_set_body(q, params))?,
            ast::CteBody::Modifying(stmt) => substitute_stmt(stmt, params)?,
        }
    }
    if let Some(ast::Distinct::On(exprs)) = &mut select.distinct {
        for expr in exprs {
            substitute_key(expr, params)?;
        }
    }
    for item in &mut select.projection {
        if let ast::SelectItem::Expr { expr, .. } = item {
            substitute_expr(expr, params)?;
        }
    }
    substitute_from(select.from.as_mut(), params)?;
    substitute_opt(select.filter.as_mut(), params)?;
    substitute_group_by(&mut select.group_by, params)?;
    substitute_opt(select.having.as_mut(), params)?;
    for order in &mut select.order_by {
        substitute_key(&mut order.expr, params)?;
    }
    bind_row_count(&mut select.limit, &mut select.limit_param, params, "LIMIT")?;
    bind_row_count(
        &mut select.offset,
        &mut select.offset_param,
        params,
        "OFFSET",
    )
}

fn substitute_table_ref(table: &mut ast::TableRef, params: &[ast::Expr]) -> Result<(), Error> {
    in_subquery(params, |params| {
        if let Some(subquery) = &mut table.subquery {
            substitute_select(subquery, params)?;
        }
        if let Some(values) = &mut table.values {
            for cell in values.iter_mut().flatten() {
                substitute_expr(cell, params)?;
            }
        }
        if let Some(set_op) = &mut table.set_op {
            substitute_set_body(&mut set_op.body, params)?;
        }
        Ok(())
    })
}

fn substitute_from(from: Option<&mut ast::FromClause>, params: &[ast::Expr]) -> Result<(), Error> {
    if let Some(from) = from {
        substitute_table_ref(&mut from.base, params)?;
        for join in &mut from.joins {
            substitute_table_ref(&mut join.table, params)?;
            if let ast::JoinCondition::On(expr) = &mut join.condition {
                substitute_expr(expr, params)?;
            }
        }
    }
    Ok(())
}

fn substitute_returning(items: &mut [ast::SelectItem], params: &[ast::Expr]) -> Result<(), Error> {
    for item in items {
        if let ast::SelectItem::Expr { expr, .. } = item {
            substitute_expr(expr, params)?;
        }
    }
    Ok(())
}

fn substitute_group_by(group_by: &mut ast::GroupBy, params: &[ast::Expr]) -> Result<(), Error> {
    match group_by {
        ast::GroupBy::Expressions(keys) => {
            for key in keys {
                substitute_key(key, params)?;
            }
            Ok(())
        },
        ast::GroupBy::Rollup(sets)
        | ast::GroupBy::Cube(sets)
        | ast::GroupBy::GroupingSets(sets) => {
            for group in sets {
                for expr in group {
                    substitute_key(expr, params)?;
                }
            }
            Ok(())
        },
    }
}

fn substitute_opt(expr: Option<&mut ast::Expr>, params: &[ast::Expr]) -> Result<(), Error> {
    expr.map_or(Ok(()), |e| substitute_expr(e, params))
}

fn substitute_expr(expr: &mut ast::Expr, params: &[ast::Expr]) -> Result<(), Error> {
    crate::stack::grow_if_short(move || substitute_expr_step(expr, params))
}

/// [`substitute_expr`], with the stack to go on with.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-expression-variant walker; length tracks the AST"
)]
fn substitute_expr_step(expr: &mut ast::Expr, params: &[ast::Expr]) -> Result<(), Error> {
    match expr {
        ast::Expr::Parameter(n) => {
            // Reading names as positions leaves every position as it is, also one past the
            // parameters, which the body is refused for where it is read.
            if QUALIFIER.with(|qualifier| qualifier.borrow().is_some()) {
                return Ok(());
            }
            let value = params.get(*n).cloned().ok_or_else(|| {
                Error::UndefinedParameter(format!("parameter ${} was not bound", *n + 1))
            })?;
            *expr = value;
            Ok(())
        },
        ast::Expr::Column(name) => {
            if let Some(index) = named_parameter(name) {
                let value = params.get(index).cloned().ok_or_else(|| {
                    Error::UndefinedParameter(format!("parameter \"{name}\" was not bound"))
                })?;
                *expr = value;
            }
            Ok(())
        },
        ast::Expr::QualifiedColumn { table, column } => {
            if !IN_SUBQUERY.get()
                && let Some(index) = qualified_parameter(table, column)
            {
                *expr = ast::Expr::Parameter(index);
            }
            Ok(())
        },
        ast::Expr::Literal(_) | ast::Expr::Spliced(_) => Ok(()),
        ast::Expr::Binary { left, right, .. } | ast::Expr::IsDistinctFrom { left, right, .. } => {
            substitute_expr(left, params)?;
            substitute_expr(right, params)
        },
        ast::Expr::Unary { expr, .. }
        | ast::Expr::IsNull { expr, .. }
        | ast::Expr::IsJson { operand: expr, .. }
        | ast::Expr::IsBool { expr, .. }
        | ast::Expr::Cast { expr, .. } => substitute_expr(expr, params),
        ast::Expr::InList { expr, list, .. } => {
            substitute_expr(expr, params)?;
            for item in list {
                substitute_expr(item, params)?;
            }
            Ok(())
        },
        ast::Expr::Between {
            expr, low, high, ..
        } => {
            substitute_expr(expr, params)?;
            substitute_expr(low, params)?;
            substitute_expr(high, params)
        },
        ast::Expr::Overlaps { s1, e1, s2, e2 } => {
            substitute_expr(s1, params)?;
            substitute_expr(e1, params)?;
            substitute_expr(s2, params)?;
            substitute_expr(e2, params)
        },
        ast::Expr::Like { expr, pattern, .. }
        | ast::Expr::SimilarTo { expr, pattern, .. }
        | ast::Expr::RegexMatch { expr, pattern, .. } => {
            substitute_expr(expr, params)?;
            substitute_expr(pattern, params)
        },
        ast::Expr::Case {
            operand,
            branches,
            default,
        } => {
            substitute_opt(operand.as_deref_mut(), params)?;
            for branch in branches {
                substitute_expr(&mut branch.when, params)?;
                substitute_expr(&mut branch.then, params)?;
            }
            substitute_opt(default.as_deref_mut(), params)
        },
        ast::Expr::Coalesce(args)
        | ast::Expr::ScalarFunction { args, .. }
        | ast::Expr::FunctionCall { args, .. }
        | ast::Expr::SetReturning { args, .. } => {
            for arg in args {
                substitute_expr(arg, params)?;
            }
            Ok(())
        },
        ast::Expr::Aggregate {
            arg,
            filter,
            separator,
            arg2,
            order_by,
            ..
        } => {
            substitute_opt(arg.as_deref_mut(), params)?;
            substitute_opt(arg2.as_deref_mut(), params)?;
            substitute_opt(separator.as_deref_mut(), params)?;
            for order in order_by {
                substitute_expr(&mut order.expr, params)?;
            }
            substitute_opt(filter.as_deref_mut(), params)
        },
        ast::Expr::Encrypt { value, key } | ast::Expr::Decrypt { value, key } => {
            substitute_expr(value, params)?;
            substitute_expr(key, params)
        },
        ast::Expr::ScalarSubquery(select)
        | ast::Expr::Exists {
            subquery: select, ..
        } => in_subquery(params, |params| substitute_select(select, params)),
        ast::Expr::InSubquery { expr, subquery, .. }
        | ast::Expr::QuantifiedComparison { expr, subquery, .. } => {
            substitute_expr(expr, params)?;
            in_subquery(params, |params| substitute_select(subquery, params))
        },
        ast::Expr::QuantifiedArray { expr, array, .. } => {
            substitute_expr(expr, params)?;
            substitute_expr(array, params)
        },
        ast::Expr::Row(items) | ast::Expr::ArrayLiteral(items) => {
            for item in items {
                substitute_expr(item, params)?;
            }
            Ok(())
        },
        ast::Expr::Subscript { base, index } => {
            substitute_expr(base, params)?;
            substitute_expr(index, params)
        },
        ast::Expr::FieldAccess { base: inner, .. }
        | ast::Expr::AllFields(inner)
        | ast::Expr::CastNamed { expr: inner, .. } => substitute_expr(inner, params),
        ast::Expr::ArraySlice { base, lower, upper } => {
            substitute_expr(base, params)?;
            for bound in [lower, upper].into_iter().flatten() {
                substitute_expr(bound, params)?;
            }
            Ok(())
        },
        ast::Expr::WindowFunction(wf) => {
            for arg in &mut wf.args {
                substitute_expr(arg, params)?;
            }
            for p in &mut wf.partition {
                substitute_expr(p, params)?;
            }
            for o in &mut wf.order {
                substitute_expr(&mut o.expr, params)?;
            }
            if let Some(filter) = wf.filter.as_mut() {
                substitute_expr(filter, params)?;
            }
            substitute_window_frame(wf.frame.as_mut(), params)?;
            Ok(())
        },
        ast::Expr::WithinGroup(wg) => substitute_within_group(wg, params),
    }
}

fn substitute_within_group(wg: &mut ast::WithinGroup, params: &[ast::Expr]) -> Result<(), Error> {
    for arg in &mut wg.args {
        substitute_expr(arg, params)?;
    }
    for o in &mut wg.order_by {
        substitute_expr(&mut o.expr, params)?;
    }
    Ok(())
}

fn substitute_window_frame(
    frame: Option<&mut ast::WindowFrame>,
    params: &[ast::Expr],
) -> Result<(), Error> {
    let Some(frame) = frame else { return Ok(()) };
    substitute_frame_bound(&mut frame.start, params)?;
    if let Some(end) = &mut frame.end {
        substitute_frame_bound(end, params)?;
    }
    Ok(())
}

fn substitute_frame_bound(
    bound: &mut ast::WindowFrameBound,
    params: &[ast::Expr],
) -> Result<(), Error> {
    match bound {
        ast::WindowFrameBound::Preceding(e) | ast::WindowFrameBound::Following(e) => {
            substitute_expr(e, params)
        },
        ast::WindowFrameBound::UnboundedPreceding
        | ast::WindowFrameBound::CurrentRow
        | ast::WindowFrameBound::UnboundedFollowing => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{bind_parameters, parameter_count};
    use crate::parser::parse;

    /// Under-supplying `Bind` reports `42P02` (`undefined_parameter`), not a syntax error.
    ///
    /// The wire checks the count before it gets here, so this arm is defence in depth and no
    /// pipeline test can reach it — which is exactly why it needs a test of its own. A driver that
    /// does reach it is told it sent too few values, not that its SQL was malformed.
    #[test]
    fn binding_too_few_values_reports_undefined_parameter() {
        let stmt = parse("SELECT * FROM t WHERE id = $1 AND name = $2").unwrap();
        let err = bind_parameters(stmt, &[Some(b"1".to_vec())])
            .expect_err("only one of two placeholders was supplied");
        assert_eq!(err.sqlstate(), "42P02", "got {err}");
        assert!(
            err.to_string().contains("$2"),
            "the message must name which placeholder is missing; got {err}"
        );
    }

    #[test]
    fn parameter_count_reports_highest_placeholder_plus_one() {
        let count = |sql: &str| parameter_count(&parse(sql).unwrap());
        assert_eq!(count("SELECT * FROM t"), 0);
        assert_eq!(count("SELECT * FROM t WHERE id = $1"), 1);
        assert_eq!(count("SELECT * FROM t WHERE id = $1 AND name = $2"), 2);
        // The highest index wins, even when reused or referenced out of order.
        assert_eq!(count("SELECT * FROM t WHERE a = $2 OR b = $2"), 2);
        assert_eq!(count("INSERT INTO t VALUES ($1, $3)"), 3);
        // Placeholders nested in expressions are counted too.
        assert_eq!(count("UPDATE t SET v = $1 WHERE id = COALESCE($2, $3)"), 3);
        // An upsert's DO UPDATE assignments and WHERE, and an INSERT's SELECT, count.
        assert_eq!(
            count("INSERT INTO t VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET v = $3"),
            3
        );
        assert_eq!(
            count("INSERT INTO t VALUES ($1) ON CONFLICT (id) DO UPDATE SET v = 1 WHERE t.v < $4"),
            4
        );
        assert_eq!(
            count("INSERT INTO t SELECT id + $1 FROM t WHERE id = $2"),
            2
        );
    }

    #[test]
    fn binds_upsert_assignments_and_insert_select() {
        let out = bound(
            "INSERT INTO t VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET v = $2 WHERE t.v <> $3",
            &[
                Some(b"7".to_vec()),
                Some(b"x".to_vec()),
                Some(b"y".to_vec()),
            ],
        );
        assert!(!out.contains("Parameter"), "{out}");
        assert!(out.contains("Text(\"y\")"), "{out}");
        let out = bound(
            "INSERT INTO t SELECT id + $1 FROM t WHERE id = $2",
            &[Some(b"20".to_vec()), Some(b"1".to_vec())],
        );
        assert!(!out.contains("Parameter"), "{out}");
        assert!(out.contains("Int(20)"), "{out}");
    }

    /// Bind params into `sql`, then re-render via the analyzer-agnostic `Debug` to confirm the
    /// placeholders became literals.
    fn bound(sql: &str, params: &[Option<Vec<u8>>]) -> String {
        let stmt = parse(sql).unwrap();
        format!("{:?}", bind_parameters(stmt, params).unwrap())
    }

    #[test]
    fn binds_int_text_and_null_in_where_and_values() {
        let out = bound(
            "SELECT * FROM t WHERE id = $1 AND name = $2",
            &[Some(b"42".to_vec()), Some(b"alice".to_vec())],
        );
        assert!(out.contains("Int(42)"), "{out}");
        assert!(out.contains("Text(\"alice\")"), "{out}");
        assert!(!out.contains("Parameter"), "{out}");

        let ins = bound(
            "INSERT INTO t VALUES ($1, $2)",
            &[Some(b"7".to_vec()), None],
        );
        assert!(ins.contains("Int(7)") && ins.contains("Null"), "{ins}");
    }

    #[test]
    fn float_and_bool_inference() {
        let out = bound(
            "SELECT * FROM t WHERE score = $1 AND active = $2",
            &[Some(b"3.5".to_vec()), Some(b"true".to_vec())],
        );
        assert!(out.contains("Float(3.5)"), "{out}");
        assert!(out.contains("Bool(true)"), "{out}");
    }

    #[test]
    fn unbound_parameter_is_rejected() {
        let stmt = parse("SELECT * FROM t WHERE id = $2").unwrap();
        assert!(bind_parameters(stmt, &[Some(b"1".to_vec())]).is_err());
    }

    #[test]
    fn no_parameters_is_a_passthrough() {
        let out = bound("SELECT id FROM t WHERE id = 1", &[]);
        assert!(
            out.contains("Int(1)") && !out.contains("Parameter"),
            "{out}"
        );
    }
}
