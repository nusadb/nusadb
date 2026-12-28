//! Evaluator for [`TypedExpr`] over a single [`Row`].
//!
//! Evaluation follows SQL's three-valued logic: `NULL` propagates through
//! arithmetic and comparison; `AND`/`OR` use the standard truth tables
//! (`FALSE AND NULL = FALSE`, `TRUE OR NULL = TRUE`, everything else with a
//! `NULL` operand is `NULL`).
//!
//! All type-compatibility checks were performed by the analyzer, so a wrong
//! operand type at this layer indicates a planner/analyzer bug rather than a
//! user error — the defensive fallback is [`ast::Value::Null`] so an internal
//! mismatch never panics.

#![allow(
    clippy::cast_precision_loss,
    reason = "intentional Int->Float widening for mixed-numeric arithmetic/comparison"
)]
#![allow(
    clippy::float_cmp,
    reason = "exact `== 0.0` is the canonical division-by-zero guard"
)]

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;

use nusadb_core::{ColumnType, StorageEngine, TxnId};

use crate::ast;
use crate::composite::CompositeVal;
use crate::error::Error;
use crate::executor::row::Row;
use crate::planner::{CompositeExpr, TypedCaseBranch, TypedExpr, TypedExprKind};

thread_local! {
    /// Stack of enclosing-query rows bound while a correlated subquery runs. The executor
    /// pushes the current outer row before evaluating a correlated subquery; an
    /// [`TypedExprKind::OuterColumn`] with `level = n` reads the `n`-th frame from the top.
    static OUTER_ROWS: RefCell<Vec<Row>> = const { RefCell::new(Vec::new()) };
}

/// Bind `row` as the innermost enclosing-query row for the lifetime of the returned guard, so a
/// correlated subquery evaluated within it can read it through [`TypedExprKind::OuterColumn`].
/// Restored (popped) on drop, so nested correlations stay aligned.
#[must_use]
pub(crate) fn bind_outer_row(row: Row) -> OuterRowGuard {
    OUTER_ROWS.with(|stack| stack.borrow_mut().push(row));
    OuterRowGuard
}

/// Pops the outer row bound by [`bind_outer_row`] on drop.
#[derive(Debug)]
pub(crate) struct OuterRowGuard;

impl Drop for OuterRowGuard {
    fn drop(&mut self) {
        OUTER_ROWS.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// The engine + transaction of the statement executing on this thread, pinned by
/// [`bind_exec_context`] for the duration of its execution. A [`TypedExprKind::NusaCall`] reads it to
/// run the function body against the same engine/transaction.
#[derive(Clone, Copy)]
struct ExecContext {
    engine: *const dyn StorageEngine,
    txn: TxnId,
}

thread_local! {
    static EXEC_CONTEXT: Cell<Option<ExecContext>> = const { Cell::new(None) };
}

/// Pin `engine` + `txn` as the execution context for the returned guard's lifetime, so a `NusaCall`
/// evaluated within it can run its body against them. Restored to the previous context on drop, so a
/// nested statement (a function body's own query) leaves the outer context intact.
#[must_use]
pub(crate) fn bind_exec_context(engine: &dyn StorageEngine, txn: TxnId) -> ExecContextGuard {
    // Erase the borrow's lifetime so the fat pointer fits a `'static` thread-local. SAFETY: this only
    // stashes the pointer; the guard restores the previous context on drop, and every read
    // (`invoke_nusa_function`) happens strictly within this call's dynamic extent, where `engine` is
    // still borrowed and alive — so the pointer is never dereferenced after it dangles.
    let engine: *const dyn StorageEngine =
        unsafe { std::mem::transmute::<&dyn StorageEngine, *const dyn StorageEngine>(engine) };
    let prev = EXEC_CONTEXT.with(|c| c.replace(Some(ExecContext { engine, txn })));
    ExecContextGuard(prev)
}

/// The transaction of the statement executing on this thread, as pinned by [`bind_exec_context`],
/// or `None` outside statement execution. Lets a path that is handed only the engine (a sequence
/// call resolved inside an expression) read the catalog under the statement's own snapshot.
pub(crate) fn exec_txn() -> Option<TxnId> {
    EXEC_CONTEXT.with(Cell::get).map(|ctx| ctx.txn)
}

/// Run `work` with the engine + transaction of the statement executing on this thread, as pinned
/// by [`bind_exec_context`], or return `None` outside statement execution.
pub(crate) fn with_exec_context<R>(work: impl FnOnce(&dyn StorageEngine, TxnId) -> R) -> Option<R> {
    let ctx = EXEC_CONTEXT.with(Cell::get)?;
    // SAFETY: the pointer was stashed by `bind_exec_context`, whose guard is still alive while the
    // context is pinned (it restores the previous one on drop), so the engine it points to is
    // borrowed and alive for this call, which ends before that guard does.
    let engine = unsafe { &*ctx.engine };
    Some(work(engine, ctx.txn))
}

/// Restores the execution context pinned by [`bind_exec_context`] on drop.
pub(crate) struct ExecContextGuard(Option<ExecContext>);

impl Drop for ExecContextGuard {
    fn drop(&mut self) {
        EXEC_CONTEXT.with(|c| c.set(self.0));
    }
}

/// Invoke a NusaScript function: run its `body` against the pinned execution context, binding
/// `arg_values` to the parameters, and return the value of its `RETURN` coerced to `return_type`.
/// Errors if there is no execution context (a `NusaCall` reached outside statement execution) or the
/// stack check refuses the call (`54001`): a (mutually) recursive function is bounded by the stack
/// its statement runs on.
fn invoke_nusa_function(
    name: &str,
    body: &str,
    param_names: &[String],
    arg_values: &[ast::Value],
    return_type: ColumnType,
) -> Result<ast::Value, Error> {
    let Some(ctx) = EXEC_CONTEXT.with(Cell::get) else {
        return Err(Error::Unsupported(format!(
            "a NusaScript function (`{name}`) cannot be called in this context"
        )));
    };
    crate::stack::check()?;
    // SAFETY: `ctx.engine` was pinned by `bind_exec_context`'s guard, which lives for the whole of the
    // statement's execution on this thread. This evaluation is reached only from within that
    // execution (a function body runs in the same pinned context), so the engine reference is live.
    let engine: &dyn StorageEngine = unsafe { &*ctx.engine };
    let block = crate::parser::parse_script_once(body)?;
    super::script::run_function_block(
        &block,
        arg_values,
        param_names,
        engine,
        ctx.txn,
        return_type,
    )
}

/// Run the body of the SQL function `def` over the evaluated `arg_values`, of the types `arg_types`,
/// for a call that is not inlined: so that each argument is evaluated once, or because the body is a
/// query that runs in full; the result is coerced to the declared return type.
fn invoke_sql_function(
    def: &crate::planner::NusaCallDef,
    arg_values: &Row,
    arg_types: &[ColumnType],
) -> Result<ast::Value, Error> {
    let Some(ctx) = EXEC_CONTEXT.with(Cell::get) else {
        return Err(Error::Unsupported(format!(
            "function `{}` cannot be called in this context",
            def.name
        )));
    };
    crate::stack::check()?;
    // SAFETY: as in `invoke_nusa_function`: the guard of `bind_exec_context` keeps `ctx.engine`
    // pinned for the whole of the statement's execution on this thread, and this is reached only
    // from within that execution.
    let engine: &dyn StorageEngine = unsafe { &*ctx.engine };
    // A body analyzed where the call is only runs, over the row of the argument values; its
    // subqueries read that row as the row enclosing them.
    if let Some(prepared) = &def.prepared {
        let value = super::ops::eval_correlated(&prepared.0, arg_values, engine, ctx.txn)?;
        return cast_value(value, def.return_type);
    }
    super::script::run_sql_function_body(def, arg_values, arg_types, engine, ctx.txn)
}

/// Read an `OuterColumn` from the bound outer-row stack: `level = 1` is the innermost enclosing
/// row. Returns `NULL` defensively if the stack is shorter than `level` or the ordinal is out of
/// range (an analyzer/executor bug rather than a user error).
pub(crate) fn outer_column(level: usize, ordinal: usize) -> Result<ast::Value, Error> {
    OUTER_ROWS.with(|stack| {
        let stack = stack.borrow();
        let Some(value) = level
            .checked_sub(1)
            .and_then(|back| stack.len().checked_sub(1)?.checked_sub(back))
            .and_then(|frame| stack.get(frame))
            .and_then(|row| row.get(ordinal))
        else {
            return Ok(ast::Value::Null);
        };
        room_for_value(large_heap_bytes(value))?;
        Ok(value.clone())
    })
}

/// Whether `text` satisfies an `IS JSON [item_type] [WITH UNIQUE KEYS]` check (the non-null,
/// pre-negation result). Invalid JSON fails every form.
fn json_predicate_holds(text: &str, item_type: ast::JsonItemType, unique_keys: bool) -> bool {
    use ast::JsonItemType as It;
    // Validity first; `type_name` is `None` exactly when `text` is not valid JSON.
    let Some(kind) = crate::json::type_name(text) else {
        return false;
    };
    let type_ok = match item_type {
        It::Value => true,
        It::Object => kind == "object",
        It::Array => kind == "array",
        // A JSON scalar is a number, string, boolean, or null — anything that is not an object or
        // array.
        It::Scalar => matches!(kind, "null" | "boolean" | "number" | "string"),
    };
    // `WITH UNIQUE KEYS` additionally requires every object's keys to be unique, recursively; a
    // non-object document is trivially unique.
    type_ok && (!unique_keys || crate::json::has_unique_keys_recursive(text) == Some(true))
}

/// An operand of a binary operator: a constant or a column of `row` read in place, anything else
/// evaluated.
fn operand<'a>(expr: &'a TypedExpr, row: &'a Row) -> Result<Cow<'a, ast::Value>, Error> {
    match &expr.kind {
        TypedExprKind::Literal(value) => Ok(Cow::Borrowed(value)),
        TypedExprKind::Column(index) => row
            .get(*index)
            .map(Cow::Borrowed)
            .ok_or(Error::MalformedTuple { offset: *index }),
        _ => eval(expr, row).map(Cow::Owned),
    }
}

/// Refuse `53200` when the statement has no room for a copy of `value` (only a large value is
/// counted).
pub(super) fn room_for_copy(value: &ast::Value) -> Result<(), Error> {
    room_for_value(large_heap_bytes(value))
}

/// The heap bytes of `value` when it is text, a document, a byte string or an array large enough to
/// be counted as a large value; `0` otherwise.
fn large_heap_bytes(value: &ast::Value) -> usize {
    let bytes = match value {
        ast::Value::Text(s) | ast::Value::Json(s) | ast::Value::JsonText(s) => s.len(),
        ast::Value::Bytes(b) => b.len(),
        ast::Value::Array(items) => items
            .len()
            .saturating_mul(std::mem::size_of::<ast::Value>()),
        _ => return 0,
    };
    if bytes < crate::memory::LARGE_BLOCK {
        0
    } else {
        super::ops::value_heap_bytes_of(value)
    }
}

/// Evaluate `expr` against `row`. The row must have one entry per column of
/// the operator's source schema; the expression's `Column(i)` nodes index
/// directly into it.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-expression-kind dispatch; length tracks the expression grammar"
)]
pub(crate) fn eval(expr: &TypedExpr, row: &Row) -> Result<ast::Value, Error> {
    crate::stack::check()?;
    match &expr.kind {
        TypedExprKind::Literal(v) => Ok(v.clone()),
        TypedExprKind::Column(index) => {
            let value = row
                .get(*index)
                .ok_or(Error::MalformedTuple { offset: *index })?;
            // A copy of a large value counts against the statement like a value it makes.
            room_for_value(large_heap_bytes(value))?;
            Ok(value.clone())
        },
        TypedExprKind::OuterColumn { level, ordinal } => outer_column(*level, *ordinal),
        // A set-returning function yields multiple rows and is expanded by the `ProjectSet` operator;
        // it must never reach the scalar evaluator.
        TypedExprKind::SetReturning { .. } => Err(Error::Internal(
            "set-returning function cannot be evaluated as a scalar value".to_owned(),
        )),
        TypedExprKind::Binary { left, op, right } => {
            let l = operand(left, row)?;
            let r = operand(right, row)?;
            apply_binary(*op, &l, &r, expr.ty)
        },
        TypedExprKind::Unary { op, expr: inner } => {
            let v = eval(inner, row)?;
            // `~` complements within the operand's width, so an operand that already overflows that
            // width (a `SUM(int)` past 2^31, say) is refused like the binary bitwise operators.
            if *op == ast::UnaryOp::BitNot {
                check_int_width(&v, expr.ty)?;
            }
            apply_unary(*op, &v)
        },
        TypedExprKind::IsNull {
            expr: inner,
            negated,
        } => {
            let v = eval(inner, row)?;
            let is_null = matches!(v, ast::Value::Null);
            Ok(ast::Value::Bool(if *negated { !is_null } else { is_null }))
        },
        TypedExprKind::IsJson {
            operand,
            negated,
            item_type,
            unique_keys,
        } => {
            let v = eval(operand, row)?;
            // Three-valued: a NULL operand yields NULL — and `IS NOT JSON` of a NULL operand is
            // still NULL (the negation of NULL is NULL).
            if matches!(v, ast::Value::Null) {
                return Ok(ast::Value::Null);
            }
            let text = match &v {
                ast::Value::Text(s) | ast::Value::Json(s) | ast::Value::JsonText(s) => s.clone(),
                // The analyzer restricts the operand to TEXT/JSON, so this is unreachable in
                // practice; fall back to the value's text form rather than mis-report.
                other => crate::display::value_text(other),
            };
            let holds = json_predicate_holds(&text, *item_type, *unique_keys);
            Ok(ast::Value::Bool(holds ^ *negated))
        },
        TypedExprKind::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            let l = eval(left, row)?;
            let r = eval(right, row)?;
            Ok(apply_is_distinct_from(&l, &r, *negated))
        },
        TypedExprKind::IsBool {
            expr: inner,
            truth,
            negated,
        } => {
            let v = eval(inner, row)?;
            Ok(apply_is_bool(&v, *truth, *negated))
        },
        TypedExprKind::InList {
            expr: inner,
            list,
            negated,
            set,
        } => eval_in_list(inner, list, *negated, set.as_ref(), row),
        TypedExprKind::Between {
            expr: inner,
            low,
            high,
            negated,
            symmetric,
        } => eval_between(inner, low, high, *negated, *symmetric, row),
        TypedExprKind::Overlaps { s1, e1, s2, e2 } => eval_overlaps(s1, e1, s2, e2, row),
        TypedExprKind::Like {
            expr: inner,
            pattern,
            negated,
            escape,
            case_insensitive,
        } => eval_like(inner, pattern, *negated, *escape, *case_insensitive, row),
        TypedExprKind::RegexMatch {
            expr: inner,
            pattern,
            case_sensitive,
            negated,
        } => eval_regex_match(inner, pattern, *case_sensitive, *negated, row),
        TypedExprKind::SimilarTo {
            expr: inner,
            pattern,
            negated,
        } => eval_similar_to(inner, pattern, *negated, row),
        TypedExprKind::Case {
            operand,
            branches,
            default,
        } => Ok(coerce_numeric_to(
            eval_case(operand.as_deref(), branches, default.as_deref(), row)?,
            expr.ty,
        )),
        TypedExprKind::Coalesce(args) => Ok(coerce_numeric_to(eval_coalesce(args, row)?, expr.ty)),
        TypedExprKind::ArrayLiteral(elems) => {
            let mut values = Vec::with_capacity(elems.len());
            for elem in elems {
                values.push(eval(elem, row)?);
            }
            check_rectangular_array(&values)?;
            // Bottom-up evaluation builds the inner arrays first, so checking each constructor's
            // own depth bounds the whole value.
            let dims = array_dimensions(&values).len();
            if dims > crate::executor::row::MAX_ARRAY_DIMS {
                return Err(crate::executor::row::array_dims_exceeded(dims));
            }
            Ok(ast::Value::Array(values))
        },
        TypedExprKind::Subscript { base, index } => eval_subscript(base, index, row),
        TypedExprKind::ArraySlice { base, lower, upper } => {
            eval_array_slice(base, lower.as_deref(), upper.as_deref(), row)
        },
        TypedExprKind::Cast(inner, try_cast, jsonb) => {
            let target = if *jsonb { ColumnType::Jsonb } else { expr.ty };
            eval_cast(inner, target, row, *try_cast)
        },
        TypedExprKind::Crypto { op, value, key } => eval_crypto(*op, value, key, row),
        // NULLIF/GREATEST/LEAST return one argument's value verbatim, but their declared type is
        // the *unified* numeric type of all arguments — coerce like CASE/COALESCE so the value
        // variant matches the type. Scoped to exactly these three: the other scalar
        // functions construct their result in the declared type already.
        TypedExprKind::ScalarFunction { func, args }
            if matches!(
                func,
                ast::ScalarFunc::Nullif | ast::ScalarFunc::Greatest | ast::ScalarFunc::Least
            ) =>
        {
            Ok(coerce_numeric_to(
                eval_scalar_function(*func, args, row)?,
                expr.ty,
            ))
        },
        TypedExprKind::ScalarFunction { func, args } => eval_scalar_function(*func, args, row),
        // A registered scalar UDF: evaluate each argument, coerce it to the UDF's declared
        // parameter type, then invoke the Rust function. The analyzer only checks *assignability*
        // (e.g. an INT argument may reach a FLOAT parameter, or a NUMERIC literal a FLOAT one), so the
        // executor must coerce here to honour the `ScalarUdfFn` contract that values arrive already in
        // the declared types. The declared types were captured into the plan node at
        // analysis time, so no per-row registry read is needed. `cast_value` passes `NULL` through.
        TypedExprKind::ScalarUdf {
            name,
            args,
            arg_types,
        } => {
            let mut values = Vec::with_capacity(args.len());
            for (arg, want) in args.iter().zip(arg_types) {
                values.push(cast_value(eval(arg, row)?, *want)?);
            }
            crate::udf::call_scalar_udf(name, &values)
        },
        // A NusaScript function: evaluate its arguments, then run the body against the pinned
        // execution context (which supplies the engine + transaction). A nested `NusaCall` in an
        // argument recurses through this same arm, reading the same pinned context.
        TypedExprKind::NusaCall { args, def } => {
            // The sequence call of an inlined function body by a literal name is resolved before
            // the rows are read where it is evaluated once; reaching it here, it would run per
            // row, which the built-in it stands for is refused.
            if let Some(func) = def.sequence_once {
                return Err(sequence_per_row(func));
            }
            let mut values = Vec::with_capacity(args.len());
            for arg in args {
                values.push(eval(arg, row)?);
            }
            // The body's statements resolve their names by the function's record.
            let body = super::function::RunningBody {
                names: std::sync::Arc::clone(&def.names),
                label: std::sync::Arc::clone(&def.label),
                made: std::rc::Rc::default(),
                protected: super::function::RunningBody::call_is_protected(def.protected),
            };
            body.refuse_frozen()?;
            // A STRICT function does not run on a NULL argument: the call is NULL.
            if def.strict && values.iter().any(|v| matches!(v, ast::Value::Null)) {
                return Ok(ast::Value::Null);
            }
            super::function::running_body(Some(body), || {
                if def.sql_body {
                    let types: Vec<ColumnType> = args.iter().map(|arg| arg.ty).collect();
                    return invoke_sql_function(def, &values, &types);
                }
                invoke_nusa_function(
                    &def.name,
                    &def.body,
                    &def.param_names,
                    &values,
                    def.return_type,
                )
            })
        },
        // `Project` runs over the single row produced by `ScalarAggregate`, whose column `slot`
        // holds the computed value for that aggregate call.
        TypedExprKind::AggregateRef(slot) => row
            .get(*slot)
            .cloned()
            .ok_or(Error::MalformedTuple { offset: *slot }),
        // `expr <op> ANY/ALL (array)`: fold `probe <op> element` over the array's elements — `ANY`
        // with OR (identity FALSE), `ALL` with AND (identity TRUE) — so an empty array yields the
        // identity and a NULL comparison propagates via 3-valued logic. A NULL / non-array right
        // operand yields NULL (as `x = ANY(NULL)` does in the reference engine).
        TypedExprKind::QuantifiedArray {
            expr,
            op,
            all,
            array,
        } => {
            let probe = eval(expr, row)?;
            let ast::Value::Array(elems) = eval(array, row)? else {
                return Ok(ast::Value::Null);
            };
            // A multidimensional array's `= ANY`/`= ALL` semantics (which leaves to compare) are not
            // yet settled, so reject it loudly rather than risk a wrong membership result. A scalar
            // probe is already rejected at analysis (its element type is the sub-array, not a scalar).
            if array_is_multidim(&elems) {
                return Err(Error::Unsupported(
                    "ANY/ALL is not supported on multidimensional arrays".to_owned(),
                ));
            }
            let mut acc = ast::Value::Bool(*all);
            for elem in &elems {
                let cmp = apply_comparison(*op, &probe, elem);
                acc = if *all {
                    apply_and(&acc, &cmp)
                } else {
                    apply_or(&acc, &cmp)
                };
            }
            Ok(acc)
        },
        // Subqueries are pre-resolved to literals by `resolve_subqueries` before any row is
        // evaluated. One surviving here sits in a position the executor does not
        // yet pre-resolve (e.g. GROUP BY) — reject honestly rather than mis-evaluate.
        TypedExprKind::ScalarSubquery(_)
        | TypedExprKind::Exists { .. }
        | TypedExprKind::InSubquery { .. }
        | TypedExprKind::QuantifiedSubquery { .. } => Err(Error::Unsupported(
            "a subquery in this position is not yet supported (only WHERE / SELECT / HAVING / \
             JOIN ON / ORDER BY)"
                .to_owned(),
        )),
        TypedExprKind::Composite(op) => eval_composite(op, row),
    }
}

/// Evaluate a composite (row) type operation. A composite value is carried as its canonical
/// `(f1,f2,…)` text form ([`ast::Value::Text`]); a `NULL` whole composite propagates as `NULL`.
fn eval_composite(op: &CompositeExpr, row: &Row) -> Result<ast::Value, Error> {
    match op {
        // `ROW(a,b,...)::T` — evaluate each field, coerce it to the declared type, then format the
        // canonical text form. A `NULL` field stays `NULL` (formatted as an empty field).
        CompositeExpr::Construct {
            fields,
            field_types,
        } => {
            let mut values = Vec::with_capacity(fields.len());
            for (field, want) in fields.iter().zip(field_types) {
                let value = eval(field, row)?;
                values.push(match want.nested_fields() {
                    // A nested composite field takes the nested value's text form, checked against
                    // the nested type and kept in its canonical spelling.
                    Some(nested) => match value {
                        ast::Value::Null => ast::Value::Null,
                        ast::Value::Text(text) => {
                            let nested = crate::composite::field_types(nested);
                            let parsed = crate::composite::parse(&text, &nested)
                                .ok_or_else(|| malformed_composite(&text))?;
                            ast::Value::Text(
                                parsed
                                    .format_within(max_value_bytes())
                                    .ok_or_else(composite_too_long)?,
                            )
                        },
                        other => {
                            return Err(malformed_composite(&crate::display::value_text(&other)));
                        },
                    },
                    None => cast_value(value, want.column_type())?,
                });
            }
            // The text is made beside the fields it is made from.
            room_for_value(values.iter().map(large_heap_bytes).sum())?;
            Ok(ast::Value::Text(
                CompositeVal::new(values)
                    .format_within(max_value_bytes())
                    .ok_or_else(composite_too_long)?,
            ))
        },
        // `'(a,b)'::T` — parse the text form against the field types, then re-emit the canonical
        // form. A `NULL` whole value passes through; a malformed literal is a loud error.
        CompositeExpr::Cast { expr, field_types } => {
            let text = match eval(expr, row)? {
                ast::Value::Null => return Ok(ast::Value::Null),
                ast::Value::Text(text) => text,
                other => return Err(malformed_composite(&crate::display::value_text(&other))),
            };
            let parsed = crate::composite::parse(&text, field_types)
                .ok_or_else(|| malformed_composite(&text))?;
            Ok(ast::Value::Text(parsed.format()))
        },
        // `(expr).field` — parse the operand's canonical form and return one field (`NULL` for a
        // `NULL` whole value or a `NULL` field).
        CompositeExpr::Field {
            base,
            field_types,
            index,
        } => {
            let text = match eval(base, row)? {
                ast::Value::Null => return Ok(ast::Value::Null),
                ast::Value::Text(text) => text,
                other => return Err(malformed_composite(&crate::display::value_text(&other))),
            };
            let parsed = crate::composite::parse(&text, field_types)
                .ok_or_else(|| malformed_composite(&text))?;
            Ok(parsed
                .fields
                .get(*index)
                .cloned()
                .unwrap_or(ast::Value::Null))
        },
        // `a <op> b` between two composites of the same type — order them field-by-field via
        // `CompositeVal::compare` (two-valued, NULL-last). A `NULL` whole operand yields `NULL`.
        CompositeExpr::Compare {
            left,
            right,
            op,
            field_types,
        } => {
            let (ast::Value::Text(lt), ast::Value::Text(rt)) =
                (eval(left, row)?, eval(right, row)?)
            else {
                // A `NULL` whole operand (or a non-text placeholder) makes the comparison `NULL`.
                return Ok(ast::Value::Null);
            };
            let lv = crate::composite::parse(&lt, field_types)
                .ok_or_else(|| malformed_composite(&lt))?;
            let rv = crate::composite::parse(&rt, field_types)
                .ok_or_else(|| malformed_composite(&rt))?;
            let ord = lv.compare_typed(&rv, field_types);
            Ok(ast::Value::Bool(match op {
                ast::BinaryOp::Eq => ord == Ordering::Equal,
                ast::BinaryOp::NotEq => ord != Ordering::Equal,
                ast::BinaryOp::Lt => ord == Ordering::Less,
                ast::BinaryOp::LtEq => ord != Ordering::Greater,
                ast::BinaryOp::Gt => ord == Ordering::Greater,
                ast::BinaryOp::GtEq => ord != Ordering::Less,
                // The analyzer only builds a composite compare for the six comparison operators.
                _ => return Ok(ast::Value::Null),
            }))
        },
    }
}

/// A loud error for a malformed composite text form the executor could not parse.
/// The size limit of one value a statement makes, in bytes (at most
/// [`crate::composite::MAX_TEXT`]).
static MAX_VALUE_BYTES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(crate::composite::MAX_TEXT);

/// Set the size limit of one value a statement makes (`0`, or more than 1 GiB, sets 1 GiB): text,
/// a byte string or a row value past it is refused with `54000` before it is made.
pub fn set_max_value_bytes(bytes: usize) {
    let bytes = if bytes == 0 {
        crate::composite::MAX_TEXT
    } else {
        bytes.min(crate::composite::MAX_TEXT)
    };
    MAX_VALUE_BYTES.store(bytes, std::sync::atomic::Ordering::Relaxed);
}

/// The size limit of one value a statement makes.
pub(super) fn max_value_bytes() -> usize {
    MAX_VALUE_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Refuse a value of `bytes` bytes a statement is about to make when it would pass the size limit
/// of one value (`54000`), or when the statement, beside the large values it already holds, has no
/// room for it (`53200`); checked before the value is made.
pub(super) fn within_value_limit(bytes: usize) -> Result<(), Error> {
    let max = max_value_bytes();
    if bytes > max {
        return Err(Error::Coded {
            message: format!("the value would exceed the maximum size of {max} bytes"),
            sqlstate: "54000",
        });
    }
    room_for_value(bytes)
}

/// Refuse `53200` when the statement, beside the large values it already holds, has no room for
/// `bytes` more ([`crate::memory::room_for`]).
pub(super) fn room_for_value(bytes: usize) -> Result<(), Error> {
    crate::memory::room_for(bytes).map_err(large_values_refused)
}

/// The refusal of a statement past what it, or every running statement, may hold in large values.
pub(super) fn large_values_refused(refused: crate::memory::Refused) -> Error {
    Error::from(refused)
}

/// Count the tree a JSON document or value is about to be read into, while the guard returned lives
/// ([`crate::memory::hold`]): its small blocks are held, its large ones counted as they are made;
/// `53200` when the statement has no room for them.
pub(super) fn hold_tree(tree: crate::json::TreeSize) -> Result<crate::memory::Held, Error> {
    hold_tree_beside(tree, 0)
}

/// [`hold_tree`] for a tree read while a value of `beside` bytes more is made from it.
fn hold_tree_beside(
    tree: crate::json::TreeSize,
    beside: usize,
) -> Result<crate::memory::Held, Error> {
    crate::memory::hold(
        tree.bytes.saturating_sub(tree.large),
        tree.large.saturating_add(beside),
    )
    .map_err(large_values_refused)
}

/// The tree the document `value` holds is read into (a JSON value, or text read as one); nothing
/// for any other value.
fn document_tree(value: Option<&ast::Value>) -> crate::json::TreeSize {
    match value {
        Some(ast::Value::Json(doc) | ast::Value::JsonText(doc) | ast::Value::Text(doc)) => {
            crate::json::tree_size(doc)
        },
        _ => crate::json::TreeSize::default(),
    }
}

/// [`hold_tree`] for the tree of the document `value` holds ([`document_tree`]).
fn hold_document(value: Option<&ast::Value>) -> Result<crate::memory::Held, Error> {
    hold_tree(document_tree(value))
}

/// One element or member of a document read on its own into a tree, counted while it is held.
fn item_tree(text: &str) -> Result<Option<(crate::memory::Held, serde_json::Value)>, Error> {
    let held = hold_tree(crate::json::tree_size(text))?;
    Ok(crate::json::parse(text).map(|tree| (held, tree)))
}

/// The elements of the outer array of `doc`, one at a time; `None` when it is not an array.
fn array_items(doc: &str) -> Option<crate::json::Items<'_>> {
    match crate::json::items(doc)? {
        (crate::json::Outer::Array, items) => Some(items),
        _ => None,
    }
}

/// The members of the outer object of `doc`, one at a time; `None` when it is not an object.
fn object_items(doc: &str) -> Option<crate::json::Items<'_>> {
    match crate::json::items(doc)? {
        (crate::json::Outer::Object, items) => Some(items),
        _ => None,
    }
}

/// What `->` (or `->>` with `text`) answers for an element or member read on its own.
fn item_value(text: &str, as_text: bool) -> Result<ast::Value, Error> {
    let Some((_held, tree)) = item_tree(text)? else {
        return Ok(ast::Value::Null);
    };
    Ok(if as_text {
        crate::json::value_text_of(&tree).map_or(ast::Value::Null, ast::Value::Text)
    } else {
        ast::Value::Json(crate::json::to_text(&tree))
    })
}

/// What an operator that needs only part of a document answers when the document's whole tree would
/// take the statement past its share: it reads the document's outer elements or members one at a
/// time ([`crate::json::items`]), each counted as it is read, and answers as when it reads the
/// whole. `None` for an operator that needs the document whole.
fn read_by_items(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Option<Result<ast::Value, Error>> {
    use ast::BinaryOp as Op;
    let ast::Value::Json(doc) = left else {
        return None;
    };
    Some(match (op, right) {
        (Op::JsonGet | Op::JsonGetText, ast::Value::Text(key)) => {
            let found = object_items(doc).and_then(|mut members| {
                members.find(|(name, _)| {
                    name.and_then(crate::json::key_text).as_deref() == Some(key.as_str())
                })
            });
            found.map_or(Ok(ast::Value::Null), |(_, value)| {
                item_value(value, op == Op::JsonGetText)
            })
        },
        (Op::JsonGet | Op::JsonGetText, ast::Value::Int(index)) => {
            let Some(len) = array_items(doc).map(Iterator::count) else {
                return Some(Ok(ast::Value::Null));
            };
            let found = crate::json::index_among(*index, len)
                .and_then(|at| array_items(doc).and_then(|mut elements| elements.nth(at)));
            found.map_or(Ok(ast::Value::Null), |(_, value)| {
                item_value(value, op == Op::JsonGetText)
            })
        },
        (Op::JsonExists, ast::Value::Text(key)) => Ok(ast::Value::Bool(
            crate::json::items(doc).is_some_and(|(outer, mut items)| match outer {
                crate::json::Outer::Object => items.any(|(name, _)| {
                    name.and_then(crate::json::key_text).as_deref() == Some(key.as_str())
                }),
                _ => items.any(|(_, value)| {
                    value.starts_with('"')
                        && crate::json::key_text(value).as_deref() == Some(key.as_str())
                }),
            }),
        )),
        (Op::JsonContains, ast::Value::Json(contained) | ast::Value::Text(contained)) => {
            contains_by_items(doc, contained)
        },
        _ => return None,
    })
}

/// `doc @> contained` read element by element (see [`read_by_items`]): the contained document is
/// read whole, the container one element or member at a time.
fn contains_by_items(doc: &str, contained: &str) -> Result<ast::Value, Error> {
    use serde_json::Value as J;
    let _held = hold_tree(crate::json::tree_size(contained))?;
    let Some(wanted) = crate::json::parse(contained) else {
        return Ok(ast::Value::Null);
    };
    let Some((outer, items)) = crate::json::items(doc) else {
        return Ok(ast::Value::Null);
    };
    let found = match (outer, &wanted) {
        (crate::json::Outer::Array, J::Array(wanted)) => {
            let mut met = vec![false; wanted.len()];
            let mut left = wanted.len();
            for (_, element) in items {
                if left == 0 {
                    break;
                }
                let Some((_tree, element)) = item_tree(element)? else {
                    return Ok(ast::Value::Null);
                };
                for (seen, want) in met.iter_mut().zip(wanted) {
                    if !*seen && crate::json::value_contains_value(&element, want) {
                        *seen = true;
                        left -= 1;
                    }
                }
            }
            left == 0
        },
        (crate::json::Outer::Array, scalar) => {
            let mut any = false;
            for (_, element) in items {
                let Some((_tree, element)) = item_tree(element)? else {
                    return Ok(ast::Value::Null);
                };
                if crate::json::value_contains_value(&element, scalar) {
                    any = true;
                    break;
                }
            }
            any
        },
        (crate::json::Outer::Object, J::Object(wanted)) => {
            let mut met = 0usize;
            for (name, value) in items {
                let Some(name) = name.and_then(crate::json::key_text) else {
                    return Ok(ast::Value::Null);
                };
                if let Some(want) = wanted.get(&name) {
                    let Some((_tree, value)) = item_tree(value)? else {
                        return Ok(ast::Value::Null);
                    };
                    if crate::json::value_contains_value(&value, want) {
                        met += 1;
                    }
                }
            }
            met == wanted.len()
        },
        (crate::json::Outer::Object, _) => false,
        (crate::json::Outer::Scalar, _) => return Ok(ast::Value::Null),
    };
    Ok(ast::Value::Bool(found))
}

/// What `jsonb_array_length` and `jsonb_typeof` answer for a document too large to read whole (see
/// [`read_by_items`]); `None` for every other function.
fn function_by_items(
    func: ast::ScalarFunc,
    vals: &[ast::Value],
) -> Option<Result<ast::Value, Error>> {
    let Some(ast::Value::Json(doc)) = vals.first() else {
        return None;
    };
    match func {
        ast::ScalarFunc::JsonArrayLength => Some(Ok(array_items(doc)
            .map_or(ast::Value::Null, |elements| {
                ast::Value::Int(i64::try_from(elements.count()).unwrap_or(i64::MAX))
            }))),
        ast::ScalarFunc::JsonTypeof => Some(Ok(match crate::json::items(doc) {
            Some((crate::json::Outer::Array, _)) => ast::Value::Text("array".to_owned()),
            Some((crate::json::Outer::Object, _)) => ast::Value::Text("object".to_owned()),
            _ => return None,
        })),
        _ => None,
    }
}

/// The rows `jsonb_array_elements` (`as_text`: `jsonb_array_elements_text`) makes of a document too
/// large to read whole, one element read at a time; none when it is not an array.
pub(super) fn elements_by_items(doc: &str, as_text: bool) -> Result<Vec<ast::Value>, Error> {
    use serde_json::Value as J;
    let mut out = Vec::new();
    for (_, element) in array_items(doc).into_iter().flatten() {
        let Some((_tree, element)) = item_tree(element)? else {
            return Ok(Vec::new());
        };
        out.push(if as_text {
            match element {
                J::Null => ast::Value::Null,
                J::String(s) => ast::Value::Text(s),
                other => ast::Value::Text(crate::json::to_text(&other)),
            }
        } else {
            ast::Value::Json(crate::json::to_text(&element))
        });
    }
    Ok(out)
}

/// The keys `jsonb_object_keys` makes of a document too large to read whole; none when it is not
/// an object.
pub(super) fn keys_by_items(doc: &str) -> Vec<ast::Value> {
    let mut keys: Vec<String> = object_items(doc)
        .into_iter()
        .flatten()
        .filter_map(|(name, _)| name.and_then(crate::json::key_text))
        .collect();
    keys.sort_by(|a, b| crate::jsonb::key_order(a, b));
    keys.into_iter().map(ast::Value::Text).collect()
}

/// The members `jsonb_each` (`as_text`: `jsonb_each_text`) makes of a document too large to read
/// whole, one value read at a time; `None` when it is not an object.
pub(super) fn members_by_items(
    doc: &str,
    as_text: bool,
) -> Result<Option<Vec<(ast::Value, ast::Value)>>, Error> {
    use serde_json::Value as J;
    let Some(members) = object_items(doc) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for (name, value) in members {
        let (Some(name), Some((_tree, value))) =
            (name.and_then(crate::json::key_text), item_tree(value)?)
        else {
            return Ok(None);
        };
        let value = if as_text {
            match value {
                J::Null => ast::Value::Null,
                J::String(s) => ast::Value::Text(s),
                other => ast::Value::Text(crate::json::to_text(&other)),
            }
        } else {
            ast::Value::Json(crate::json::to_text(&value))
        };
        out.push((name, value));
    }
    out.sort_by(|a, b| crate::jsonb::key_order(&a.0, &b.0));
    Ok(Some(
        out.into_iter()
            .map(|(k, v)| (ast::Value::Text(k), v))
            .collect(),
    ))
}

/// Append the canonical JSON text of `value` to `out`, counting the tree it is read into while it
/// is written ([`crate::json::value_tree_size`]): a document is built one value at a time, so
/// only one of them is read into a tree at once.
pub(super) fn append_json(value: &ast::Value, out: &mut String) -> Result<(), Error> {
    if let ast::Value::Text(text) = value {
        // A string is escaped straight into the document, into room made for it once (and for the
        // separator or bracket after it): no tree of it and no copy.
        out.reserve(json_string_len(text).saturating_add(1));
        crate::json::append_string(text, out);
        return Ok(());
    }
    let _tree = hold_tree(crate::json::value_tree_size(value))?;
    crate::json::append_text(&crate::json::value_to_json(value), out);
    Ok(())
}

/// The canonical text of a JSON array of `values`, built one value at a time ([`append_json`]).
pub(super) fn json_array_text<'a>(
    values: impl IntoIterator<Item = &'a ast::Value>,
) -> Result<String, Error> {
    let mut out = String::from("[");
    for (i, value) in values.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        append_json(value, &mut out)?;
    }
    out.push(']');
    Ok(out)
}

/// The canonical text of a JSON object of `pairs`, built one value at a time ([`append_json`]): keys
/// in their canonical order, of a key given twice its last value.
pub(super) fn json_object_text(pairs: Vec<(String, &ast::Value)>) -> Result<String, Error> {
    let mut out = String::from("{");
    for (i, (key, value)) in crate::json::members_in_order(pairs).into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&crate::json::string_literal(&key));
        out.push(':');
        append_json(value, &mut out)?;
    }
    out.push('}');
    Ok(out)
}

/// The bytes a `||` operand contributes to the value it makes: those of a text, a JSON document or
/// a byte string, and what the elements of an array take (other operands are small).
fn concat_operand_len(value: &ast::Value) -> usize {
    match value {
        ast::Value::Text(s) | ast::Value::Json(s) | ast::Value::JsonText(s) => s.len(),
        ast::Value::Bytes(b) => b.len(),
        ast::Value::Array(_) => super::ops::value_bytes(value),
        _ => 0,
    }
}

/// A row value whose text would pass the size limit of one value.
fn composite_too_long() -> Error {
    Error::Coded {
        message: format!(
            "row value exceeds the maximum size of {} bytes",
            max_value_bytes()
        ),
        sqlstate: "54000",
    }
}

fn malformed_composite(text: &str) -> Error {
    Error::InvalidParameterValue(format!("malformed composite value {text:?}"))
}

/// Evaluate `encrypt(value, key)` / `decrypt(value, key)`. A `NULL` value or key
/// yields `NULL` (SQL-style propagation); otherwise both are `Text` (the
/// analyzer guaranteed it) and the result is the hex ciphertext or recovered
/// plaintext.
fn eval_crypto(
    op: crate::planner::CryptoOp,
    value: &TypedExpr,
    key: &TypedExpr,
    row: &Row,
) -> Result<ast::Value, Error> {
    use crate::planner::CryptoOp;
    let (ast::Value::Text(value), ast::Value::Text(key)) = (eval(value, row)?, eval(key, row)?)
    else {
        // A NULL operand (or any non-text, which the analyzer rules out) → NULL.
        return Ok(ast::Value::Null);
    };
    let out = match op {
        CryptoOp::Encrypt => super::crypto::encrypt(&value, &key)?,
        CryptoOp::Decrypt => super::crypto::decrypt(&value, &key)?,
    };
    Ok(ast::Value::Text(out))
}

/// Which side(s) a [`pad`] / [`trim`] helper acts on.
#[derive(Clone, Copy)]
enum PadSide {
    Left,
    Right,
}

/// Which side(s) a [`trim`] helper strips.
#[derive(Clone, Copy)]
enum TrimSide {
    Left,
    Right,
    Both,
}

/// The trees a JSON function reads its arguments into while it runs, counted while they are held
/// ([`hold_tree`]): the document it reads whole, and the value `jsonb_set` / `jsonb_insert` place in
/// it, asked for together as they are held together.
fn documents_read(
    func: ast::ScalarFunc,
    vals: &[ast::Value],
) -> Result<crate::memory::Held, Error> {
    use ast::ScalarFunc as F;
    match func {
        F::JsonTypeof
        | F::JsonbStripNulls
        | F::JsonbPretty
        | F::JsonbExists
        | F::JsonbPathExists
        | F::JsonbPathMatch
        | F::JsonbExtractPath
        | F::JsonbExtractPathText
        | F::JsonbPathQueryFirst
        | F::JsonbPathQueryArray
        | F::JsonArrayLength => hold_document(vals.first()),
        F::JsonbSet | F::JsonbInsert => hold_tree(
            document_tree(vals.first()).and(
                vals.get(2)
                    .map_or_else(Default::default, crate::json::value_tree_size),
            ),
        ),
        _ => Ok(crate::memory::Held::nothing()),
    }
}

/// A `TIMESTAMP`, `TIMESTAMPTZ`, `TIME` or `TIMETZ` value rounded to `precision` fractional
/// digits of a second; any other value as it is.
pub(crate) fn round_temporal(value: &ast::Value, precision: i64) -> ast::Value {
    let precision = u8::try_from(precision.clamp(0, 6)).unwrap_or(6);
    match value {
        ast::Value::Timestamp(t) => {
            ast::Value::Timestamp(crate::temporal::round_instant_micros(*t, precision))
        },
        ast::Value::TimestampTz(t) => {
            ast::Value::TimestampTz(crate::temporal::round_instant_micros(*t, precision))
        },
        ast::Value::Time(t) => ast::Value::Time(crate::temporal::round_micros(*t, precision)),
        ast::Value::TimeTz(t) => ast::Value::TimeTz(crate::temporal::round_timetz(*t, precision)),
        other => other.clone(),
    }
}

/// `set_config(name, value, is_local)`: a `NULL` value resets the parameter, a `NULL` `is_local`
/// is false, and a `NULL` name is refused.
fn eval_set_config(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let [name, value, local] = args else {
        return Err(Error::FunctionArgs(
            "set_config() expects 3 arguments".to_owned(),
        ));
    };
    let ast::Value::Text(name) = eval(name, row)? else {
        return Err(Error::InvalidParameterValue(
            "set_config() requires a parameter name".to_owned(),
        ));
    };
    let value = match eval(value, row)? {
        ast::Value::Text(v) => Some(v),
        _ => None,
    };
    let local = matches!(eval(local, row)?, ast::Value::Bool(true));
    super::session_ctx::set_config(&name, value.as_deref(), local).map(ast::Value::Text)
}

/// The refusal of the sequence built-in `func` where it would run once for each row, which would
/// advance its sequence by one value for the whole statement.
fn sequence_per_row(func: ast::ScalarFunc) -> Error {
    Error::Unsupported(format!(
        "{}() is only supported where it is evaluated once, in a SELECT without FROM or a VALUES \
         row; it cannot be used in a per-row query (scan, WHERE, or UPDATE)",
        func.name()
    ))
}

/// Evaluate a scalar built-in function. Most functions are NULL-strict: every
/// argument is evaluated and a `NULL` in any of them yields `NULL`. The variadic `CONCAT`/`CONCAT_WS`
/// are the exception — they skip `NULL` arguments and are dispatched first. The analyzer guarantees
/// arity and argument types, so an unmatched shape here signals an internal bug and falls back to
/// `NULL` rather than panicking (consistent with this module's defensive contract).
#[allow(
    clippy::too_many_lines,
    reason = "one arm per built-in function; a flat dispatch table is clearer than splitting it"
)]
fn eval_scalar_function(
    func: ast::ScalarFunc,
    args: &[TypedExpr],
    row: &Row,
) -> Result<ast::Value, Error> {
    use ast::ScalarFunc as F;
    use ast::Value::{Int, Text};
    // The niladic clock built-ins take no arguments — resolve them from the statement's
    // pinned wall clock before the argument-collection below (which expects at least one value).
    match func {
        // GROUPING(...) is rewritten by the analyzer against the query's grouping sets before
        // evaluation; reaching the per-row evaluator means it was used without GROUP BY.
        F::Grouping => {
            return Err(Error::InvalidGrouping(
                "GROUPING is only allowed in an aggregated query with GROUP BY".to_owned(),
            ));
        },
        // `NOW()`, `TRANSACTION_TIMESTAMP()` and `CURRENT_TIMESTAMP` read the transaction's start;
        // `STATEMENT_TIMESTAMP()` reads the client statement's start.
        F::Now | F::CurrentTimestamp => {
            return Ok(ast::Value::TimestampTz(
                super::clock::transaction_now_micros(),
            ));
        },
        F::StatementTimestamp => {
            return Ok(ast::Value::TimestampTz(super::clock::statement_now_micros()));
        },
        // The calendar-reading clock built-ins observe the session-local wall clock (the
        // transaction instant shifted by the session zone); `CURRENT_TIME` carries the zone (a
        // `timetz`).
        F::CurrentDate => {
            let wall = super::clock::transaction_now_micros().saturating_add(session_zone_micros());
            let days = wall.div_euclid(super::clock::MICROS_PER_DAY);
            return Ok(ast::Value::Date(
                i32::try_from(days).unwrap_or(if days < 0 { i32::MIN } else { i32::MAX }),
            ));
        },
        F::CurrentTime => {
            let wall = super::clock::transaction_now_micros().saturating_add(session_zone_micros());
            return Ok(ast::Value::TimeTz(crate::temporal::pack_timetz(
                wall.rem_euclid(super::clock::MICROS_PER_DAY),
                super::statement_tz_offset_secs(),
            )));
        },
        F::LocalTimestamp => {
            return Ok(ast::Value::Timestamp(
                super::clock::transaction_now_micros().saturating_add(session_zone_micros()),
            ));
        },
        F::LocalTime => {
            let wall = super::clock::transaction_now_micros().saturating_add(session_zone_micros());
            return Ok(ast::Value::Time(
                wall.rem_euclid(super::clock::MICROS_PER_DAY),
            ));
        },
        // `CURRENT_USER` is the role the statement acts as, `SESSION_USER` the role the session
        // logged in as, which `SET ROLE` does not change.
        F::CurrentUser => {
            return Ok(Text(super::session_ctx::current_user()));
        },
        F::SessionUser => {
            return Ok(Text(super::session_ctx::session_user()));
        },
        // Niladic system built-ins: read the pinned session context.
        F::Version => {
            return Ok(Text(format!("NusaDB {}", crate::VERSION)));
        },
        F::CurrentDatabase => {
            return Ok(Text(super::session_ctx::current_database()));
        },
        F::BackendPid => {
            return Ok(super::session_ctx::connection_pid()
                .map_or(crate::ast::Value::Null, |pid| {
                    crate::ast::Value::Int(i64::from(pid))
                }));
        },
        F::CurrentSchema => {
            return Ok(
                super::temp_schemas::current_schema_pinned().map_or(crate::ast::Value::Null, Text)
            );
        },
        // UUID generator: a fresh random v4 UUID per call. Entropy comes from the OS
        // CSPRNG (`getrandom`), deliberately *not* the seedable `RANDOM()` PRNG (`super::rng`), so
        // generated UUIDs stay unpredictable and unique even after `SETSEED`. RFC 4122 §4.4: 16
        // random bytes with the version nibble pinned to 4 and the variant bits to `10`. An entropy
        // failure is surfaced as an honest error rather than a panic.
        F::UuidGenerateV4 => {
            let mut bytes = [0u8; 16];
            getrandom::fill(&mut bytes).map_err(|e| {
                Error::Core(nusadb_core::Error::Io(std::io::Error::other(format!(
                    "entropy failure generating UUID: {e}"
                ))))
            })?;
            bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
            bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant 10xx (RFC 4122)
            return Ok(ast::Value::Uuid(bytes));
        },
        // Sequence built-ins are side-effecting / session-stateful, so they are resolved against the
        // engine BEFORE the per-row loop (`resolve_sequence_calls`), where the executor can guarantee
        // exactly one evaluation. Reaching the pure per-row evaluator means the call sits in a context
        // that evaluates it per row (a scan projection, WHERE, UPDATE assignment) — which would
        // silently under-advance the sequence — so reject it loudly rather than return a wrong value.
        F::SequenceNext | F::SequenceCurrent | F::SequenceSet => {
            return Err(sequence_per_row(func));
        },
        // Advisory-lock built-ins are side-effecting and session-scoped, resolved once before the
        // per-row loop (`resolve_sequence_calls`) exactly like the sequence built-ins. Reaching the
        // per-row evaluator means the call sits in a per-row context (scan/WHERE/UPDATE), where a
        // lock taken once and broadcast to every row would be wrong — reject it loudly.
        F::TryAdvisoryLock | F::AdvisoryUnlock | F::AdvisoryUnlockAll => {
            return Err(Error::Unsupported(format!(
                "{}() is only supported where it is evaluated once, in a SELECT without FROM; it \
                 cannot be used in a per-row query (scan, WHERE, or UPDATE)",
                func.name()
            )));
        },
        // Cancelling a session's statement acts at every call, for the row it is called for.
        F::CancelSession => return eval_cancel_session(args, row),
        F::TerminateSession => return eval_terminate_session(args, row),
        // CONCAT / CONCAT_WS skip NULL arguments instead of propagating NULL, so they cannot use
        // the NULL-strict collection below.
        F::Concat => return eval_concat(args, row),
        F::ConcatWs => return eval_concat_ws(args, row),
        // Conditional functions have their own NULL semantics: NULLIF is NULL-aware, and
        // GREATEST/LEAST skip NULL arguments rather than propagating.
        F::Nullif => return eval_nullif(args, row),
        F::Greatest => return eval_greatest_least(args, row, true),
        F::Least => return eval_greatest_least(args, row, false),
        // TO_JSON / JSON_BUILD_OBJECT serialize their arguments to JSON; a NULL argument becomes JSON
        // `null` rather than propagating NULL, so they skip the NULL-strict collection below.
        F::ToJson => return eval_to_json_text(args, row),
        F::ToJsonb => return eval_to_json(args, row),
        F::RowToJson => return eval_row_to_json(args, row),
        F::JsonBuildObject => return eval_json_build_object_text(args, row),
        F::JsonbBuildObject => return eval_json_build_object(args, row),
        F::JsonBuildArray => return eval_json_build_array_text(args, row),
        F::JsonbBuildArray => return eval_json_build_array(args, row),
        // ARRAY_APPEND/PREPEND/CAT/POSITION/POSITIONS/REMOVE do not propagate NULL (a NULL element is
        // stored / searched, a NULL array operand is empty / NULL), so they skip the NULL-strict
        // collection. ARRAY_REPLACE likewise treats a NULL `from`/`to` as a real element.
        F::ArrayAppend
        | F::ArrayPrepend
        | F::ArrayCat
        | F::ArrayPosition
        | F::ArrayPositions
        | F::ArrayRemove => {
            return eval_array_mutate(func, args, row);
        },
        F::ArrayReplace => return eval_array_replace(args, row),
        // ARRAY_FILL stores its `value` (possibly NULL) into every slot, so it must see a NULL value
        // rather than propagate it away.
        F::ArrayFill => return eval_array_fill(args, row),
        // FORMAT substitutes its arguments into specifiers itself (a NULL renders per specifier, not
        // by propagating), so it skips the NULL-strict collection.
        F::Format => return eval_format(args, row),
        // JSONB_SET_LAX treats a NULL new_value as meaningful (per its null_value_treatment), so it
        // must see its arguments rather than propagate the first NULL away.
        F::JsonbSetLax => return eval_jsonb_set_lax(args, row),
        // XMLCONCAT skips NULL arguments (rather than propagating the first one) and yields NULL only
        // when every argument is NULL, so it must inspect its arguments itself.
        F::XmlConcat => return eval_xmlconcat(args, row),
        // QUOTE_NULLABLE renders a NULL argument as the unquoted text `NULL` (for dynamic SQL) instead
        // of propagating NULL, so it skips the NULL-strict collection below.
        F::QuoteNullable => return eval_quote_nullable(args, row),
        // NUM_NONNULLS / NUM_NULLS count their arguments by NULL-ness — they inspect NULLs rather
        // than propagating them, so they skip the NULL-strict collection below.
        F::NumNonNulls => return eval_num_nulls(args, row, false),
        F::NumNulls => return eval_num_nulls(args, row, true),
        // A range constructor reads a NULL bound as "unbounded on that side", so it must see its
        // arguments rather than propagate the first NULL away.
        F::Int4Range | F::Int8Range | F::NumRange | F::DateRange | F::TsRange | F::TsTzRange => {
            return eval_range_constructor(func, args, row);
        },
        // STRING_TO_ARRAY is not NULL-strict on its delimiter: a NULL delimiter means "split into
        // individual characters" rather than propagating NULL, so it skips the NULL-strict collection.
        F::StringToArray => return eval_string_to_array(args, row),
        // SET_CONFIG reads a NULL value as a reset and a NULL `is_local` as false.
        F::SetConfig => return eval_set_config(args, row),
        _ => {},
    }
    let mut vals = Vec::with_capacity(args.len());
    for arg in args {
        let v = eval(arg, row)?;
        if matches!(v, ast::Value::Null) {
            return Ok(ast::Value::Null);
        }
        vals.push(v);
    }
    if reads_json_as_jsonb(func) {
        for value in &mut vals {
            if let ast::Value::JsonText(_) = value {
                *value = as_jsonb(value)?.into_owned();
            }
        }
    }
    let _trees = match documents_read(func, &vals) {
        Ok(held) => held,
        Err(refused) => return function_by_items(func, &vals).unwrap_or(Err(refused)),
    };
    Ok(match (func, vals.as_slice()) {
        (F::Length, [Text(s)]) => Int(char_len(s)),
        // Over a BIT string, LENGTH and BIT_LENGTH are the bit count; OCTET_LENGTH is the byte count.
        (F::Length | F::BitLength, [ast::Value::Bit(b)]) => {
            Int(i64::try_from(b.len()).unwrap_or(i64::MAX))
        },
        (F::OctetLength, [ast::Value::Bit(b)]) => {
            Int(i64::try_from(crate::bit::packed_len(b.len())).unwrap_or(i64::MAX))
        },
        // Over BYTEA, LENGTH == OCTET_LENGTH == the byte count; BIT_LENGTH is 8x.
        (F::Length | F::OctetLength, [ast::Value::Bytes(b)]) => {
            Int(i64::try_from(b.len()).unwrap_or(i64::MAX))
        },
        (F::BitLength, [ast::Value::Bytes(b)]) => {
            Int(i64::try_from(b.len().saturating_mul(8)).unwrap_or(i64::MAX))
        },
        // OCTET_LENGTH = UTF-8 byte count; BIT_LENGTH = 8× that.
        (F::OctetLength, [Text(s)]) => Int(i64::try_from(s.len()).unwrap_or(i64::MAX)),
        (F::BitLength, [Text(s)]) => {
            Int(i64::try_from(s.len()).map_or(i64::MAX, |n| n.saturating_mul(8)))
        },
        // Over an `lseg`, LENGTH is the segment's Euclidean length, as a FLOAT.
        (F::Length, [ast::Value::Geometry(crate::geometry::GeomVal::Lseg { x1, y1, x2, y2 })]) => {
            ast::Value::Float(crate::geometry::lseg_length(*x1, *y1, *x2, *y2))
        },
        // Over a `path`, LENGTH is the total of the inter-vertex segments (plus the closing segment
        // for a closed path), as a FLOAT.
        (F::Length, [ast::Value::Geometry(crate::geometry::GeomVal::Path { points, closed })]) => {
            ast::Value::Float(crate::geometry::path_length(points, *closed))
        },
        // Over a `tsvector`, LENGTH is the number of distinct lexemes, as an INT.
        (F::Length, [ast::Value::Tsvector(v)]) => Int(i64::from(crate::fts::tsvector_length(v)?)),
        (F::Upper, [Text(s)]) => Text(s.chars().map(upper_char).collect()),
        (F::Lower, [Text(s)]) => Text(s.chars().map(lower_char).collect()),
        // XML_IS_WELL_FORMED[_CONTENT] check content mode; the _DOCUMENT form checks a single root.
        (F::XmlIsWellFormed | F::XmlIsWellFormedContent, [Text(s)]) => {
            ast::Value::Bool(crate::xml::validate(s, crate::xml::XmlMode::Content).is_ok())
        },
        (F::XmlIsWellFormedDocument, [Text(s)]) => {
            ast::Value::Bool(crate::xml::validate(s, crate::xml::XmlMode::Document).is_ok())
        },
        // XMLCOMMENT(text): wrap in `<!--...-->`. The content must not contain `--` or end with `-`,
        // which would break the comment syntax — a loud error, matching the reference engine.
        (F::XmlComment, [Text(s)]) => {
            if s.contains("--") || s.ends_with('-') {
                return Err(Error::Coded {
                    message: "invalid XML comment".to_owned(),
                    sqlstate: "2200S", // invalid_xml_comment
                });
            }
            ast::Value::Xml(format!("<!--{s}-->"))
        },
        (F::Sha224, [ast::Value::Bytes(b)]) => ast::Value::Bytes(super::crypto::sha224(b)),
        (F::Sha256, [ast::Value::Bytes(b)]) => ast::Value::Bytes(super::crypto::sha256(b)),
        (F::Sha384, [ast::Value::Bytes(b)]) => ast::Value::Bytes(super::crypto::sha384(b)),
        (F::Sha512, [ast::Value::Bytes(b)]) => ast::Value::Bytes(super::crypto::sha512(b)),
        (F::Md5, [Text(s)]) => Text(super::crypto::md5_hex(s)),
        (F::Substring, [Text(s), Int(start)]) => substring(s, *start, None)?,
        // The POSIX-regex form `substring(s FROM 'pattern')` — dispatched by
        // the analyzer when the second argument types TEXT.
        (F::Substring, [Text(s), Text(pattern)]) => substring_regex(s, pattern)?,
        (F::Substring, [Text(s), Int(start), Int(len)]) => substring(s, *start, Some(*len))?,
        (F::Overlay, [Text(s), Text(r), Int(start)]) => Text(overlay(s, r, *start, None)),
        (F::Overlay, [Text(s), Text(r), Int(start), Int(len)]) => {
            Text(overlay(s, r, *start, Some(*len)))
        },
        (F::Replace, [Text(s), Text(from), Text(to)]) => Text(replace(s, from, to)),
        (F::Position, [Text(sub), Text(hay)]) => Int(position(sub, hay)),
        (F::Lpad, [Text(s), Int(len)]) => {
            within_value_limit(padded_len(s, *len, " "))?;
            Text(pad(s, *len, " ", PadSide::Left))
        },
        (F::Lpad, [Text(s), Int(len), Text(fill)]) => {
            within_value_limit(padded_len(s, *len, fill))?;
            Text(pad(s, *len, fill, PadSide::Left))
        },
        (F::Rpad, [Text(s), Int(len)]) => {
            within_value_limit(padded_len(s, *len, " "))?;
            Text(pad(s, *len, " ", PadSide::Right))
        },
        (F::Rpad, [Text(s), Int(len), Text(fill)]) => {
            within_value_limit(padded_len(s, *len, fill))?;
            Text(pad(s, *len, fill, PadSide::Right))
        },
        (F::LTrim, [Text(s)]) => Text(trim(s, None, TrimSide::Left)),
        (F::LTrim, [Text(s), Text(set)]) => Text(trim(s, Some(set), TrimSide::Left)),
        (F::RTrim, [Text(s)]) => Text(trim(s, None, TrimSide::Right)),
        (F::RTrim, [Text(s), Text(set)]) => Text(trim(s, Some(set), TrimSide::Right)),
        (F::BTrim, [Text(s)]) => Text(trim(s, None, TrimSide::Both)),
        (F::BTrim, [Text(s), Text(set)]) => Text(trim(s, Some(set), TrimSide::Both)),
        (F::Left, [Text(s), Int(n)]) => Text(left(s, *n)),
        (F::Right, [Text(s), Int(n)]) => Text(right(s, *n)),
        (F::SplitPart, [Text(s), Text(delim), Int(n)]) => Text(split_part(s, delim, *n)?),
        (F::Reverse, [Text(s)]) => Text(reverse(s)),
        (F::QuoteLiteral, [Text(s)]) => Text(quote_literal(s)),
        (F::QuoteIdent, [Text(s)]) => Text(quote_ident(s)),
        (F::StartsWith, [Text(s), Text(prefix)]) => {
            ast::Value::Bool(s.starts_with(prefix.as_str()))
        },
        (F::Ascii, [Text(s)]) => Int(s.chars().next().map_or(0, |c| i64::from(u32::from(c)))),
        (F::Chr, [Int(n)]) => {
            // The reference engine rejects the NUL code point (a NUL byte cannot appear in TEXT)
            // rather than producing a `"\0"` string.
            if *n == 0 {
                return Err(Error::InvalidParameterValue(
                    "null character not permitted".to_owned(),
                ));
            }
            char::from_u32(u32::try_from(*n).unwrap_or(u32::MAX))
                .map_or(ast::Value::Null, |c| Text(c.to_string()))
        },
        (F::Initcap, [Text(s)]) => Text(initcap(s)),
        (F::Repeat, [Text(s), Int(n)]) => {
            let n = usize::try_from(*n).unwrap_or(0);
            within_value_limit(s.len().saturating_mul(n))?;
            Text(s.repeat(n))
        },
        // STRPOS(s, sub) is POSITION(sub IN s) with the haystack-first argument order.
        (F::Strpos, [Text(haystack), Text(needle)]) => Int(position(needle, haystack)),
        (F::Translate, [Text(s), Text(from), Text(to)]) => Text(translate(s, from, to)),
        (F::RegexpReplace, [Text(s), Text(pat), Text(repl)]) => {
            Text(regexp_replace(s, pat, repl, "")?)
        },
        (F::RegexpReplace, [Text(s), Text(pat), Text(repl), Text(flags)]) => {
            Text(regexp_replace(s, pat, repl, flags)?)
        },
        (F::RegexpMatch, [Text(s), Text(pat)]) => regexp_match(s, pat, "")?,
        (F::RegexpMatch, [Text(s), Text(pat), Text(flags)]) => regexp_match(s, pat, flags)?,
        (F::RegexpLike, [Text(s), Text(pat)]) => ast::Value::Bool(regexp_like(s, pat, "")?),
        (F::RegexpLike, [Text(s), Text(pat), Text(flags)]) => {
            ast::Value::Bool(regexp_like(s, pat, flags)?)
        },
        (F::RegexpCount, [Text(s), Text(pat)]) => Int(regexp_count(s, pat, 1, "")?),
        (F::RegexpCount, [Text(s), Text(pat), Int(start)]) => {
            Int(regexp_count(s, pat, *start, "")?)
        },
        (F::RegexpCount, [Text(s), Text(pat), Int(start), Text(flags)]) => {
            Int(regexp_count(s, pat, *start, flags)?)
        },
        (F::RegexpInstr, [Text(s), Text(pat)]) => Int(regexp_instr(s, pat, 1, 1, 0, "", 0)?),
        (F::RegexpInstr, [Text(s), Text(pat), Int(start)]) => {
            Int(regexp_instr(s, pat, *start, 1, 0, "", 0)?)
        },
        (F::RegexpInstr, [Text(s), Text(pat), Int(start), Int(n)]) => {
            Int(regexp_instr(s, pat, *start, *n, 0, "", 0)?)
        },
        (F::RegexpInstr, [Text(s), Text(pat), Int(start), Int(n), Int(endopt)]) => {
            Int(regexp_instr(s, pat, *start, *n, *endopt, "", 0)?)
        },
        (
            F::RegexpInstr,
            [
                Text(s),
                Text(pat),
                Int(start),
                Int(n),
                Int(endopt),
                Text(flags),
            ],
        ) => Int(regexp_instr(s, pat, *start, *n, *endopt, flags, 0)?),
        (
            F::RegexpInstr,
            [
                Text(s),
                Text(pat),
                Int(start),
                Int(n),
                Int(endopt),
                Text(flags),
                Int(subexpr),
            ],
        ) => Int(regexp_instr(s, pat, *start, *n, *endopt, flags, *subexpr)?),
        (F::RegexpSubstr, [Text(s), Text(pat)]) => regexp_substr(s, pat, 1, 1, "", 0)?,
        (F::RegexpSubstr, [Text(s), Text(pat), Int(start)]) => {
            regexp_substr(s, pat, *start, 1, "", 0)?
        },
        (F::RegexpSubstr, [Text(s), Text(pat), Int(start), Int(n)]) => {
            regexp_substr(s, pat, *start, *n, "", 0)?
        },
        (F::RegexpSubstr, [Text(s), Text(pat), Int(start), Int(n), Text(flags)]) => {
            regexp_substr(s, pat, *start, *n, flags, 0)?
        },
        (
            F::RegexpSubstr,
            [
                Text(s),
                Text(pat),
                Int(start),
                Int(n),
                Text(flags),
                Int(subexpr),
            ],
        ) => regexp_substr(s, pat, *start, *n, flags, *subexpr)?,
        (F::RegexpSplitToArray, [Text(s), Text(pat)]) => regexp_split_to_array(s, pat, "")?,
        (F::RegexpSplitToArray, [Text(s), Text(pat), Text(flags)]) => {
            regexp_split_to_array(s, pat, flags)?
        },
        // JSON inspection: a JSON value arrives as `Json`, or `Text` for a coerced literal.
        (F::JsonTypeof, [ast::Value::JsonText(s)]) => Text(crate::json_text::kind(s).to_owned()),
        (F::JsonTypeof, [ast::Value::Json(s) | Text(s)]) => {
            crate::json::type_name(s).map_or(ast::Value::Null, |t| Text(t.to_owned()))
        },
        (F::JsonStripNulls, [doc]) => {
            ast::Value::JsonText(crate::json_text::strip_nulls(&json_text_of(doc)))
        },
        (F::JsonbStripNulls, [ast::Value::Json(s) | Text(s)]) => {
            crate::json::strip_nulls(s).map_or(ast::Value::Null, ast::Value::Json)
        },
        (F::JsonbPretty, [ast::Value::Json(s) | Text(s)]) => {
            crate::json::pretty(s).map_or(ast::Value::Null, Text)
        },
        // JSONB_EXISTS(json, key) → the `?` operator as a function (the tokenizer reserves `?` for
        // parameters): TRUE if `key` is a top-level object key / array string element / scalar string.
        (F::JsonbExists, [ast::Value::Json(s) | Text(s), Text(key)]) => {
            ast::Value::Bool(crate::json::has_key(s, key))
        },
        // Full-text search: the two-argument forms name their configuration explicitly; the
        // one-argument forms use the default configuration, `english` — the same default as the reference engine's
        // stock `default_text_search_config`.
        (F::ToTsvector, [Text(config), Text(text)]) => {
            ast::Value::Tsvector(crate::fts::to_tsvector(config, text)?)
        },
        (F::ToTsquery, [Text(config), Text(text)]) => {
            ast::Value::Tsquery(crate::fts::to_tsquery(config, text)?)
        },
        (F::PlaintoTsquery, [Text(config), Text(text)]) => {
            ast::Value::Tsquery(crate::fts::plainto_tsquery(config, text)?)
        },
        (F::ToTsvector, [Text(text)]) => {
            ast::Value::Tsvector(crate::fts::to_tsvector("english", text)?)
        },
        (F::ToTsquery, [Text(text)]) => {
            ast::Value::Tsquery(crate::fts::to_tsquery("english", text)?)
        },
        (F::PlaintoTsquery, [Text(text)]) => {
            ast::Value::Tsquery(crate::fts::plainto_tsquery("english", text)?)
        },
        (F::PhrasetoTsquery, [Text(config), Text(text)]) => {
            ast::Value::Tsquery(crate::fts::phraseto_tsquery(config, text)?)
        },
        (F::PhrasetoTsquery, [Text(text)]) => {
            ast::Value::Tsquery(crate::fts::phraseto_tsquery("english", text)?)
        },
        // Relevance ranking: the two-argument forms use the default normalization (0); the optional
        // third argument is the normalization bit-mask. The score is a `real` (float4). The document
        // and query are the native `tsvector`/`tsquery` (a text operand is accepted too).
        (
            F::TsRank,
            [
                ast::Value::Tsvector(v) | Text(v),
                ast::Value::Tsquery(q) | Text(q),
            ],
        ) => real_value(crate::fts::ts_rank(v, q, 0)?),
        (
            F::TsRank,
            [
                ast::Value::Tsvector(v) | Text(v),
                ast::Value::Tsquery(q) | Text(q),
                Int(m),
            ],
        ) => real_value(crate::fts::ts_rank(v, q, *m as i32)?),
        (
            F::TsRankCd,
            [
                ast::Value::Tsvector(v) | Text(v),
                ast::Value::Tsquery(q) | Text(q),
            ],
        ) => real_value(crate::fts::ts_rank_cd(v, q, 0)?),
        (
            F::TsRankCd,
            [
                ast::Value::Tsvector(v) | Text(v),
                ast::Value::Tsquery(q) | Text(q),
                Int(m),
            ],
        ) => real_value(crate::fts::ts_rank_cd(v, q, *m as i32)?),
        // The forms with a `{D, C, B, A}` weights array first.
        (
            F::TsRank | F::TsRankCd,
            [
                ast::Value::Array(weights),
                ast::Value::Tsvector(v) | Text(v),
                ast::Value::Tsquery(q) | Text(q),
                rest @ ..,
            ],
        ) if rest.len() <= 1 => {
            let weights = crate::fts::weights_from(&rank_weights(weights)?)?;
            let method = match rest {
                [Int(m)] => *m as i32,
                _ => 0,
            };
            real_value(if func == F::TsRank {
                crate::fts::ts_rank_weighted(&weights, v, q, method)?
            } else {
                crate::fts::ts_rank_cd_weighted(&weights, v, q, method)?
            })
        },
        // NUMNODE(tsquery) → node count; STRIP(tsvector) → lexemes only; SETWEIGHT(tsvector, weight)
        // → every position reweighted. A text operand is accepted too (parsed as the target type).
        (F::Numnode, [ast::Value::Tsquery(q) | Text(q)]) => Int(i64::from(crate::fts::numnode(q)?)),
        // TSQUERY_PHRASE(a, b[, distance]) — the function form of `tsquery <-> tsquery`.
        (
            F::TsqueryPhrase,
            [
                ast::Value::Tsquery(a) | Text(a),
                ast::Value::Tsquery(b) | Text(b),
            ],
        ) => ast::Value::Tsquery(crate::fts::tsquery_phrase(a, b, 1)?),
        (
            F::TsqueryPhrase,
            [
                ast::Value::Tsquery(a) | Text(a),
                ast::Value::Tsquery(b) | Text(b),
                Int(n),
            ],
        ) => ast::Value::Tsquery(crate::fts::tsquery_phrase(a, b, *n)?),
        (F::Strip, [ast::Value::Tsvector(v) | Text(v)]) => {
            ast::Value::Tsvector(crate::fts::strip(v)?)
        },
        (F::Setweight, [ast::Value::Tsvector(v) | Text(v), Text(w)]) => {
            ast::Value::Tsvector(crate::fts::setweight(v, w)?)
        },
        // RRF_SCORE(rank [, k]) — the Reciprocal Rank Fusion contribution 1/(k + rank), with k
        // defaulting to 60, the standard constant. Each rank comes from a RANK() window
        // over one ranked list; summing the contributions fuses the lists (FTS + vector hybrid
        // search). Out-of-domain inputs are loud errors, not silent inf/NaN.
        (F::RrfScore, [Int(rank)]) => rrf_score(*rank, 60)?,
        (F::RrfScore, [Int(rank), Int(k)]) => rrf_score(*rank, *k)?,
        // JSONB_PATH_EXISTS(json, path) → TRUE if the jsonpath matches anywhere; an unsupported or
        // invalid path is a runtime error (mirroring JSONB_PATH_QUERY).
        (F::JsonbPathExists, [ast::Value::Json(s) | Text(s), Text(path)]) => {
            let matches = crate::json::path_query(s, path)
                .map_err(|why| jsonpath_error("jsonb_path_exists", why, s, path))?;
            ast::Value::Bool(!matches.is_empty())
        },
        // JSONB_PATH_MATCH(json, path) → the boolean result of the predicate check, or NULL when the
        // predicate is unknown / not a single boolean; an unusable path is a runtime error.
        (F::JsonbPathMatch, [ast::Value::Json(s) | Text(s), Text(path)]) => {
            crate::json::path_match(s, path)
                .map_err(|why| jsonpath_error("jsonb_path_match", why, s, path))?
                .map_or(ast::Value::Null, ast::Value::Bool)
        },
        // JSONB_EXTRACT_PATH(json, VARIADIC path) → the value at the key/index path as JSON (the
        // variadic form of `#>`), or NULL if a step is missing.
        (F::JsonbExtractPath, [ast::Value::Json(doc) | Text(doc), path @ ..]) => {
            let parts = json_path_parts(path);
            crate::json::get_path(doc, &parts).map_or(ast::Value::Null, ast::Value::Json)
        },
        // JSON_EXTRACT_PATH(json, VARIADIC path) → the value at the path as written in the text.
        (F::JsonExtractPath, [doc, path @ ..]) => {
            let text = json_text_of(doc);
            crate::json_text::at_path(&text, &json_path_parts(path))
                .map_or(ast::Value::Null, |found| {
                    ast::Value::JsonText(found.to_owned())
                })
        },
        (F::JsonExtractPathText, [doc, path @ ..]) => {
            let text = json_text_of(doc);
            match crate::json_text::at_path(&text, &json_path_parts(path)) {
                Some(found) => crate::json_text::scalar_text(found)?.map_or(ast::Value::Null, Text),
                None => ast::Value::Null,
            }
        },
        // JSONB_EXTRACT_PATH_TEXT(json, VARIADIC path) → the value at the path as TEXT (the variadic
        // form of `#>>`; a JSON null becomes SQL NULL).
        (F::JsonbExtractPathText, [ast::Value::Json(doc) | Text(doc), path @ ..]) => {
            let parts = json_path_parts(path);
            crate::json::get_path_text(doc, &parts).map_or(ast::Value::Null, Text)
        },
        // JSONB_PATH_QUERY_FIRST(json, path) → the first match as JSON, or NULL; an unsupported or
        // invalid path is a runtime error (mirroring JSONB_PATH_QUERY).
        (F::JsonbPathQueryFirst, [ast::Value::Json(s) | Text(s), Text(path)]) => {
            let matches = crate::json::path_query(s, path)
                .map_err(|why| jsonpath_error("jsonb_path_query_first", why, s, path))?;
            matches
                .into_iter()
                .next()
                .map_or(ast::Value::Null, ast::Value::Json)
        },
        (F::JsonbObject, [ast::Value::Array(items)]) => json_object_from_pairs(items)?,
        (F::JsonbObject, [ast::Value::Array(keys), ast::Value::Array(vals)]) => {
            json_object_from_kv(keys, vals)?
        },
        (F::JsonObject, [ast::Value::Array(items)]) => {
            if !items.len().is_multiple_of(2) {
                return Err(Error::InvalidParameterValue(
                    "array must have even number of elements".to_owned(),
                ));
            }
            let (keys, vals): (Vec<_>, Vec<_>) = items
                .chunks_exact(2)
                .filter_map(|pair| pair.first().zip(pair.get(1)))
                .unzip();
            json_object_text_from(&keys, &vals)?
        },
        (F::JsonObject, [ast::Value::Array(keys), ast::Value::Array(vals)]) => {
            if keys.len() != vals.len() {
                return Err(Error::InvalidParameterValue(
                    "mismatched array dimensions".to_owned(),
                ));
            }
            json_object_text_from(
                &keys.iter().collect::<Vec<_>>(),
                &vals.iter().collect::<Vec<_>>(),
            )?
        },
        (F::JsonbPathQueryArray, [ast::Value::Json(s) | Text(s), Text(path)]) => {
            let matches = crate::json::path_query(s, path)
                .map_err(|why| jsonpath_error("jsonb_path_query_array", why, s, path))?;
            let mut out = String::from("[");
            for found in matches.iter().filter_map(|m| crate::json::parse(m)) {
                if out.len() > 1 {
                    out.push(',');
                }
                crate::json::append_text(&found, &mut out);
            }
            out.push(']');
            ast::Value::Json(out)
        },
        (F::JsonArrayLength, [ast::Value::JsonText(s)]) => crate::json_text::elements(s)
            .map_or(ast::Value::Null, |elements| {
                Int(i64::try_from(elements.len()).unwrap_or(i64::MAX))
            }),
        (F::JsonArrayLength, [ast::Value::Json(s) | Text(s)]) => {
            crate::json::array_length(s).map_or(ast::Value::Null, Int)
        },
        // JSONB_SET(target, path, new_value [, create_missing]).
        (F::JsonbSet, [target, ast::Value::Array(path), new]) => json_set(target, path, new, true),
        (
            F::JsonbSet,
            [
                target,
                ast::Value::Array(path),
                new,
                ast::Value::Bool(create),
            ],
        ) => json_set(target, path, new, *create),
        // JSONB_INSERT(target, path, new_value [, insert_after]) — insert without overwriting.
        (F::JsonbInsert, [target, ast::Value::Array(path), new]) => {
            json_insert(target, path, new, false)
        },
        (
            F::JsonbInsert,
            [
                target,
                ast::Value::Array(path),
                new,
                ast::Value::Bool(after),
            ],
        ) => json_insert(target, path, new, *after),
        // `current_setting(name [, missing_ok])` → the parameter's value as `SHOW` reports it.
        (F::CurrentSetting, [Text(name)]) => {
            super::session_ctx::current_setting_value(name, false)?.map_or(ast::Value::Null, Text)
        },
        (F::CurrentSetting, [Text(name), ast::Value::Bool(missing_ok)]) => {
            super::session_ctx::current_setting_value(name, *missing_ok)?
                .map_or(ast::Value::Null, Text)
        },
        // Date/time functions. The field is the leading Text literal the analyzer attached.
        // EXTRACT yields an exact NUMERIC; DATE_PART the double-precision form.
        (F::Extract, [Text(field), src]) => extract_decimal_value(field, src)?,
        (F::DatePart, [Text(field), src]) => extract_value(field, src)?,
        (F::DateTrunc, [Text(field), src]) => date_trunc_value(field, src)?,
        (F::Age, [end]) => age_value(end, None)?,
        (F::Age, [end, start]) => age_value(end, Some(start))?,
        (F::AtTimeZone, [value, zone]) => at_time_zone_value(value, zone)?,
        // TO_CHAR formats a temporal value or a number; TO_DATE/TO_TIMESTAMP parse text.
        (
            F::ToChar,
            [
                src @ (Int(_) | ast::Value::Float(_) | ast::Value::Numeric(_)),
                Text(fmt),
            ],
        ) => to_char_numeric(src, fmt)?,
        (F::ToChar, [src, Text(fmt)]) => to_char_value(src, fmt),
        (F::ToDate, [Text(s), Text(fmt)]) => to_date_value(s, fmt)?,
        (F::ToTimestamp, [Text(s), Text(fmt)]) => to_timestamp_value(s, fmt)?,
        // `to_timestamp(epoch_seconds)` → TIMESTAMPTZ.
        (F::ToTimestamp, [epoch]) => to_timestamp_epoch(epoch)?,
        // `to_number(text, format)` → NUMERIC: read the digits/sign/decimal point.
        (F::ToNumber, [Text(s), Text(_fmt)]) => to_number_value(s)?,
        // MAKE_DATE(year, month, day) → DATE, erroring on a non-existent calendar day.
        (F::MakeDate, [Int(y), Int(m), Int(d)]) => crate::temporal::make_date(*y, *m, *d)
            .map(ast::Value::Date)
            .ok_or_else(|| {
                Error::DatetimeOverflow(format!("make_date(): {y}-{m}-{d} is not a valid date"))
            })?,
        // MAKE_TIME(h, mi, sec) — seconds is double precision, so fractional seconds are kept as
        // microseconds. The seconds field, rounded to whole microseconds, must be in
        // `[0, 60s)`; the hour/minute fields are range-checked by `make_time(_, _, 0)`.
        (F::MakeTime, [Int(h), Int(mi), secs]) => {
            let s = to_f64(secs);
            let base = crate::temporal::make_time(*h, *mi, 0).ok_or_else(|| {
                Error::DatetimeOverflow(format!("make_time(): {h}:{mi}:{s} is not a valid time"))
            })?;
            #[allow(
                clippy::cast_possible_truncation,
                reason = "the seconds field is bounds-checked to [0, 60_000_000) micros below"
            )]
            let sec_micros = (s * 1_000_000.0).round() as i64;
            if !(0..60_000_000).contains(&sec_micros) {
                return Err(Error::DatetimeOverflow(format!(
                    "make_time(): seconds {s} is out of range [0, 60)"
                )));
            }
            ast::Value::Time(base + sec_micros)
        },
        // MAKE_TIMESTAMP(y, mo, d, h, mi, s) → TIMESTAMP, erroring on invalid fields.
        (F::MakeTimestamp, [Int(y), Int(mo), Int(d), Int(h), Int(mi), Int(s)]) => {
            crate::temporal::make_timestamp(*y, *mo, *d, *h, *mi, *s)
                .map(ast::Value::Timestamp)
                .ok_or_else(|| {
                    Error::DatetimeOverflow(format!(
                        "make_timestamp(): {y}-{mo}-{d} {h}:{mi}:{s} is not valid"
                    ))
                })?
        },
        (F::MakeTimestamptz, [Int(y), Int(mo), Int(d), Int(h), Int(mi), Int(s)]) => {
            crate::temporal::make_timestamp(*y, *mo, *d, *h, *mi, *s)
                .and_then(|wall| wall.checked_sub(session_zone_micros()))
                .map(ast::Value::TimestampTz)
                .ok_or_else(|| {
                    Error::DatetimeOverflow(format!(
                        "make_timestamptz(): {y}-{mo}-{d} {h}:{mi}:{s} is not valid"
                    ))
                })?
        },
        // MAKE_INTERVAL(years, months, weeks, days, hours, mins, secs) → INTERVAL. Every field is
        // optional and positional, defaulting to 0; the seconds field may arrive as FLOAT or INT.
        (F::MakeInterval, fields) => {
            let int_at = |i: usize| -> i64 {
                match fields.get(i) {
                    Some(Int(n)) => *n,
                    _ => 0,
                }
            };
            // The seconds field is FLOAT, but a coerced INT or a NUMERIC literal (e.g. `1.5`) can also
            // reach here since both widen to FLOAT at the call site without an inserted cast.
            let secs = fields.get(6).map_or(0.0, to_f64);
            ast::Value::Interval(
                crate::interval::Interval::make(
                    int_at(0),
                    int_at(1),
                    int_at(2),
                    int_at(3),
                    int_at(4),
                    int_at(5),
                    secs,
                )
                .ok_or_else(interval_overflow)?,
            )
        },
        // JUSTIFY_DAYS / JUSTIFY_HOURS / JUSTIFY_INTERVAL(interval) — roll 30 days → 1 month and/or
        // 24 hours → 1 day, keeping each lower field signed and in range.
        (F::JustifyDays, [ast::Value::Interval(iv)]) => {
            ast::Value::Interval(iv.justify_days().ok_or_else(interval_overflow)?)
        },
        (F::JustifyHours, [ast::Value::Interval(iv)]) => {
            ast::Value::Interval(iv.justify_hours().ok_or_else(interval_overflow)?)
        },
        (F::JustifyInterval, [ast::Value::Interval(iv)]) => {
            ast::Value::Interval(iv.justify_interval().ok_or_else(interval_overflow)?)
        },
        // SCALE / MIN_SCALE(numeric) → int; TRIM_SCALE(numeric) → numeric. An INT argument
        // coerces to a scale-0 decimal, so all three are zero-scale for it.
        (F::Scale, [ast::Value::Numeric(d)]) => ast::Value::Int(i64::from(d.scale)),
        (F::Scale | F::MinScale, [Int(_)]) => Int(0),
        (F::MinScale, [ast::Value::Numeric(d)]) => ast::Value::Int(i64::from(d.min_scale())),
        (F::TrimScale, [ast::Value::Numeric(d)]) => ast::Value::Numeric(d.trim_scale()),
        (F::TrimScale, [Int(i)]) => ast::Value::Numeric(crate::numeric::Decimal::from_i64(*i)),
        // ISFINITE(value) — always true for the (finite-only) NUMERIC / temporal values here; a NULL
        // argument already returned NULL via the strict collection above.
        (F::IsFinite, [_]) => ast::Value::Bool(true),
        // ENCODE(bytea, format) → text (`hex` / `escape`); DECODE(text, format) → bytea.
        (F::Encode, [ast::Value::Bytes(b), Text(fmt)]) => Text(encode_bytea(b, fmt)?),
        (F::Decode, [Text(s), Text(fmt)]) => ast::Value::Bytes(decode_bytea(s, fmt)?),
        (F::ConvertTo, [Text(s), Text(enc)]) => {
            require_utf8_encoding(enc)?;
            ast::Value::Bytes(s.clone().into_bytes())
        },
        (F::ConvertFrom, [ast::Value::Bytes(b), Text(enc)]) => {
            require_utf8_encoding(enc)?;
            Text(String::from_utf8(b.clone()).map_err(|_| {
                Error::InvalidParameterValue("convert_from(): bytes are not valid UTF8".to_owned())
            })?)
        },
        // DATE_BIN(stride, source, origin) → snap `source` to its bin aligned to `origin`.
        (
            F::DateBin,
            [
                ast::Value::Interval(stride),
                ast::Value::Timestamp(source),
                ast::Value::Timestamp(origin),
            ],
        ) => {
            if stride.months != 0 {
                return Err(Error::InvalidParameterValue(
                    "date_bin: the stride interval must not contain months or years".to_owned(),
                ));
            }
            crate::temporal::date_bin(stride.days, stride.micros, *source, *origin)
                .map(ast::Value::Timestamp)
                .ok_or_else(|| {
                    Error::InvalidParameterValue(
                        "date_bin: the stride must be positive and the result in range".to_owned(),
                    )
                })?
        },
        // RANDOM() is volatile — a fresh value per row; SETSEED(x) pins the generator seed.
        (F::Random, []) => ast::Value::Float(super::rng::next_f64()),
        // CLOCK_TIMESTAMP() reads the wall clock on every call, so it advances within a statement.
        (F::ClockTimestamp, []) => ast::Value::TimestampTz(super::clock::wall_clock_micros()),
        // UUIDV7([shift]) is volatile and strictly increasing per process; see `executor::uuid`.
        (F::UuidGenerateV7, []) => ast::Value::Uuid(super::uuid::uuid_v7(None)?),
        (F::UuidGenerateV7, [ast::Value::Interval(shift)]) => {
            ast::Value::Uuid(super::uuid::uuid_v7(Some(shift))?)
        },
        (F::UuidExtractTimestamp, [ast::Value::Uuid(u)]) => {
            super::uuid::extract_timestamp_micros(u)
                .map_or(ast::Value::Null, ast::Value::TimestampTz)
        },
        (F::UuidExtractVersion, [ast::Value::Uuid(u)]) => {
            super::uuid::extract_version(u).map_or(ast::Value::Null, Int)
        },
        // The argument is a FLOAT, or an INT/NUMERIC that coerces to one (a plain decimal
        // literal like `SETSEED(0.5)` now types as NUMERIC).
        (
            F::Setseed,
            [v @ (ast::Value::Float(_) | ast::Value::Int(_) | ast::Value::Numeric(_))],
        ) => {
            super::rng::set_seed(to_f64(v));
            ast::Value::Bool(true)
        },
        // PI() → the constant π (niladic).
        (F::Pi, []) => ast::Value::Float(std::f64::consts::PI),
        // MACADDR8 overloads: `trunc` keeps the first three bytes (the OUI) and zeros the rest;
        // `macaddr8_set7bit` sets the locally-administered bit of the first byte. Matched before the
        // numeric-`trunc` dispatch below so the MACADDR8 argument is not routed to `eval_math`.
        (F::Trunc, [ast::Value::Macaddr8(m)]) => ast::Value::Macaddr8(crate::macaddr8::trunc(*m)),
        (F::Trunc, [ast::Value::Macaddr(m)]) => ast::Value::Macaddr(crate::macaddr::trunc(*m)),
        (F::Macaddr8Set7bit, [ast::Value::Macaddr8(m)]) => {
            ast::Value::Macaddr8(crate::macaddr8::set7bit(*m))
        },
        // Geometric constructors and box accessors. Arguments are non-NULL here (the strict
        // collection above returned NULL otherwise); the analyzer fixed their kinds.
        (F::PointCtor, [a, b]) => {
            ast::Value::Geometry(crate::geometry::GeomVal::point(to_f64(a), to_f64(b)))
        },
        (
            F::BoxCtor,
            [
                ast::Value::Geometry(crate::geometry::GeomVal::Point { x: ax, y: ay }),
                ast::Value::Geometry(crate::geometry::GeomVal::Point { x: bx, y: by }),
            ],
        ) => ast::Value::Geometry(crate::geometry::GeomVal::make_box(*ax, *ay, *bx, *by)),
        (
            F::GeomArea,
            [
                ast::Value::Geometry(crate::geometry::GeomVal::Box {
                    high_x,
                    high_y,
                    low_x,
                    low_y,
                }),
            ],
        ) => ast::Value::Float(crate::geometry::box_area(*high_x, *high_y, *low_x, *low_y)),
        (F::GeomArea, [ast::Value::Geometry(crate::geometry::GeomVal::Circle { r, .. })]) => {
            ast::Value::Float(crate::geometry::circle_area(*r))
        },
        (
            F::GeomCenter,
            [
                ast::Value::Geometry(crate::geometry::GeomVal::Box {
                    high_x,
                    high_y,
                    low_x,
                    low_y,
                }),
            ],
        ) => ast::Value::Geometry(crate::geometry::box_center(
            *high_x, *high_y, *low_x, *low_y,
        )),
        (
            F::GeomCenter,
            [ast::Value::Geometry(crate::geometry::GeomVal::Circle { cx, cy, .. })],
        ) => ast::Value::Geometry(crate::geometry::GeomVal::point(*cx, *cy)),
        (
            F::GeomHeight,
            [ast::Value::Geometry(crate::geometry::GeomVal::Box { high_y, low_y, .. })],
        ) => ast::Value::Float(crate::geometry::box_height(*high_y, *low_y)),
        (
            F::GeomWidth,
            [ast::Value::Geometry(crate::geometry::GeomVal::Box { high_x, low_x, .. })],
        ) => ast::Value::Float(crate::geometry::box_width(*high_x, *low_x)),
        (F::GeomRadius, [ast::Value::Geometry(crate::geometry::GeomVal::Circle { r, .. })]) => {
            ast::Value::Float(*r)
        },
        (F::GeomDiameter, [ast::Value::Geometry(crate::geometry::GeomVal::Circle { r, .. })]) => {
            ast::Value::Float(crate::geometry::circle_diameter(*r))
        },
        // NPOINTS(path) — the vertex count.
        (F::GeomNpoints, [ast::Value::Geometry(crate::geometry::GeomVal::Path { points, .. })]) => {
            ast::Value::Int(crate::geometry::path_npoints(points))
        },
        // NPOINTS(polygon) — the vertex count.
        (F::GeomNpoints, [ast::Value::Geometry(crate::geometry::GeomVal::Polygon { points })]) => {
            ast::Value::Int(crate::geometry::polygon_npoints(points))
        },
        // ISOPEN/ISCLOSED(path) — the open/closed flag.
        (F::GeomIsOpen, [ast::Value::Geometry(crate::geometry::GeomVal::Path { closed, .. })]) => {
            ast::Value::Bool(!*closed)
        },
        (
            F::GeomIsClosed,
            [ast::Value::Geometry(crate::geometry::GeomVal::Path { closed, .. })],
        ) => ast::Value::Bool(*closed),
        // Math functions — numeric-polymorphic, dispatched on value type within.
        (
            F::Abs
            | F::Round
            | F::Ceil
            | F::Floor
            | F::Sign
            | F::Mod
            | F::Power
            | F::Sqrt
            | F::Ln
            | F::Log
            | F::Log10
            | F::Exp
            | F::Sin
            | F::Cos
            | F::Tan
            | F::Asin
            | F::Acos
            | F::Atan
            | F::Atan2
            | F::Cot
            | F::Cbrt
            | F::Sinh
            | F::Cosh
            | F::Tanh
            | F::Asinh
            | F::Acosh
            | F::Atanh
            | F::Gcd
            | F::Lcm
            | F::Div
            | F::Degrees
            | F::Radians
            | F::Trunc,
            _,
        ) => eval_math(func, vals.as_slice())?,
        // TO_HEX renders the two's-complement bit pattern of the argument. The reference engine has
        // two overloads: `to_hex(int4)` masks to 32 bits (so `to_hex(-1)` = `ffffffff`) and
        // `to_hex(int8)` uses all 64 bits (`ffffffffffffffff`). Dispatch on the argument's declared
        // type; int2/int4 mask to 32 bits, int8 keeps all 64.
        (F::ToHex, [Int(n)]) => {
            let bits = u64::from_ne_bytes(n.to_ne_bytes());
            let value = if matches!(args.first().map(|a| a.ty), Some(ColumnType::BigInt)) {
                bits
            } else {
                bits & 0xFFFF_FFFF
            };
            Text(format!("{value:x}"))
        },
        (F::Factorial, [Int(n)]) => factorial(*n)?,
        // BIT_COUNT(n) — set bits in the two's-complement 64-bit value; 0..=64, never panics.
        (F::BitCount, [Int(n)]) => Int(i64::from(n.count_ones())),
        // WIDTH_BUCKET(operand, low, high, count) — the count argument is INT after analysis.
        (F::WidthBucket, [op, low, high, Int(count)]) => {
            width_bucket(to_f64(op), to_f64(low), to_f64(high), *count)?
        },
        // CARDINALITY(arr) — the **total** element count across every dimension (the product of the
        // dimension lengths): a 2-D `[[1,2],[3,4]]` is 4, not 2. An empty array is 0. A NULL array
        // already returned NULL above.
        (F::Cardinality, [ast::Value::Array(items)]) => {
            let total: usize = array_dimensions(items).iter().product();
            Int(i64::try_from(total).unwrap_or(i64::MAX))
        },
        // ARRAY_DIMS(arr): `[1:d1][1:d2]…` — one bracket per dimension (`[1:2][1:2]` for a 2×2 array).
        // NULL for an empty array (which has no dimensions).
        (F::ArrayDims, [ast::Value::Array(items)]) => {
            if items.is_empty() {
                ast::Value::Null
            } else {
                use std::fmt::Write as _;
                let mut dims_text = String::new();
                for d in array_dimensions(items) {
                    let _ = write!(dims_text, "[1:{d}]");
                }
                Text(dims_text)
            }
        },
        // NUSADB_ARRAY_FITS(arr, 'type'): every element fits the narrower element type, or the
        // first one that does not is an out-of-range error.
        (F::ArrayFits, [array @ ast::Value::Array(_), Text(ty)]) => {
            let mut value = array.clone();
            super::row::fit_array_elements(&mut value, super::row::narrowed_element_type(ty)?)?;
            ast::Value::Bool(true)
        },
        // NUSADB_TIME_NARROW(value, p): the value rounded to p fractional digits; NUSADB_TIME_FITS
        // whether it has no more than that.
        (F::TimeNarrow, [value, Int(p)]) => round_temporal(value, *p),
        (F::TimeFits, [value, Int(p)]) => ast::Value::Bool(round_temporal(value, *p) == *value),
        // NUSADB_ARRAY_NARROW(arr, 'type'): the array with its elements brought to the type.
        (F::ArrayNarrow, [array @ ast::Value::Array(_), Text(ty)]) => {
            let mut value = array.clone();
            super::row::fit_array_elements(&mut value, super::row::narrowed_element_type(ty)?)?;
            value
        },
        // ARRAY_NDIMS(arr): the number of dimensions — 2 for `[[1,2],[3,4]]`, 1 for a flat array,
        // NULL for an empty array (which has no dimensions); a NULL array already returned NULL above.
        (F::ArrayNdims, [ast::Value::Array(items)]) => {
            if items.is_empty() {
                ast::Value::Null
            } else {
                Int(i64::try_from(array_dimensions(items).len()).unwrap_or(i64::MAX))
            }
        },
        // ARRAY_LENGTH(arr, dim) / ARRAY_UPPER(arr, dim): the length along dimension `dim` (1-based);
        // the upper bound equals the length for a lower bound of 1. NULL when `dim` is outside the
        // array's dimensionality (and for an empty array, which has none).
        (F::ArrayLength | F::ArrayUpper, [ast::Value::Array(items), Int(dim)]) => {
            let dims = array_dimensions(items);
            match usize::try_from(*dim)
                .ok()
                .and_then(|d| dims.get(d.checked_sub(1)?))
            {
                Some(&len) if !items.is_empty() => Int(i64::try_from(len).unwrap_or(i64::MAX)),
                _ => ast::Value::Null,
            }
        },
        // PARSE_IDENT(text [, strict]): split a qualified identifier into its parts as TEXT[].
        (F::ParseIdent, [Text(s)]) => parse_ident_value(s, true)?,
        (F::ParseIdent, [Text(s), ast::Value::Bool(strict)]) => parse_ident_value(s, *strict)?,
        // GET_BYTE(bytea, n): the n-th byte (0-based) as INT; an out-of-range index is a loud error.
        (F::GetByte, [ast::Value::Bytes(b), Int(n)]) => {
            match usize::try_from(*n).ok().and_then(|i| b.get(i)) {
                Some(&byte) => Int(i64::from(byte)),
                None => return Err(byte_index_out_of_range(*n, b.len())),
            }
        },
        // SET_BYTE(bytea, n, v): the binary string with byte n set to the low 8 bits of v.
        (F::SetByte, [ast::Value::Bytes(b), Int(n), Int(v)]) => {
            match usize::try_from(*n).ok().filter(|&i| i < b.len()) {
                Some(i) => {
                    let mut bytes = b.clone();
                    if let Some(slot) = bytes.get_mut(i) {
                        *slot = u8::try_from(v.rem_euclid(256)).unwrap_or(0);
                    }
                    ast::Value::Bytes(bytes)
                },
                None => return Err(byte_index_out_of_range(*n, b.len())),
            }
        },
        // TRIM_ARRAY(arr, n): drop the last `n` elements; `n` must be between 0 and the length. A
        // NULL operand yields NULL.
        (F::TrimArray, [arr, count]) => match (arr, count) {
            (ast::Value::Array(items), Int(n)) => {
                let len = items.len();
                let keep = usize::try_from(*n)
                    .ok()
                    .filter(|&n| n <= len)
                    .map(|n| len - n)
                    .ok_or_else(|| {
                        Error::InvalidParameterValue(format!(
                            "number of elements to trim must be between 0 and {len}"
                        ))
                    })?;
                ast::Value::Array(items.iter().take(keep).cloned().collect())
            },
            _ => ast::Value::Null,
        },
        // ARRAY_LOWER(arr, dim): the lower bound — always 1 for an existing dimension, NULL otherwise.
        (F::ArrayLower, [ast::Value::Array(items), Int(dim)]) => {
            let dims = array_dimensions(items);
            match usize::try_from(*dim)
                .ok()
                .and_then(|d| dims.get(d.checked_sub(1)?))
            {
                Some(_) if !items.is_empty() => Int(1),
                _ => ast::Value::Null,
            }
        },
        // ARRAY_TO_STRING(arr, sep): join the non-NULL elements' text with `sep`. A multidimensional
        // array flattens in row-major order first, so `{{1,2},{3,4}}` joins as `1,2,3,4`.
        (F::ArrayToString, [ast::Value::Array(items), Text(sep)]) => {
            let mut flat = Vec::new();
            flatten_array_into(items, &mut flat);
            Text(
                flat.iter()
                    .filter(|v| !matches!(v, ast::Value::Null))
                    .map(crate::display::value_text)
                    .collect::<Vec<_>>()
                    .join(sep),
            )
        },
        // STRING_TO_ARRAY is handled by `eval_string_to_array` before the NULL-strict collection.
        // Vector distance functions. NULL operands already returned NULL above.
        (F::L2Distance | F::CosineDistance | F::InnerProduct | F::L1Distance, args) => {
            eval_vector_distance(func, args)?
        },
        // Unary vector functions: dimension count (INT) and Euclidean norm (FLOAT).
        (F::VectorDims, [ast::Value::Vector(v)]) => {
            ast::Value::Int(i64::try_from(v.len()).unwrap_or(i64::MAX))
        },
        (F::VectorNorm, [ast::Value::Vector(v)]) => ast::Value::Float(crate::vector::norm(v)),
        // INET/CIDR functions. NULL operands already returned NULL above.
        (F::InetHost, [ast::Value::Inet(a)]) => ast::Value::Text(a.host()),
        (F::InetMasklen, [ast::Value::Inet(a)]) => ast::Value::Int(i64::from(a.masklen)),
        (F::InetFamily, [ast::Value::Inet(a)]) => ast::Value::Int(a.family()),
        (F::InetNetwork, [ast::Value::Inet(a)]) => ast::Value::Inet(a.to_cidr()),
        (F::InetBroadcast, [ast::Value::Inet(a)]) => ast::Value::Inet(a.broadcast()),
        (F::InetSetMasklen, [ast::Value::Inet(a), ast::Value::Int(n)]) => {
            match u8::try_from(*n).ok().and_then(|m| a.with_masklen(m)) {
                Some(v) => ast::Value::Inet(v),
                None => {
                    return Err(Error::Coded {
                        message: format!("invalid mask length for {}: {n}", a.format()),
                        sqlstate: "22023",
                    });
                },
            }
        },
        (F::InetNetmask, [ast::Value::Inet(a)]) => ast::Value::Inet(a.netmask()),
        (F::InetHostmask, [ast::Value::Inet(a)]) => ast::Value::Inet(a.hostmask()),
        (F::InetAbbrev, [ast::Value::Inet(a)]) => ast::Value::Text(a.abbrev()),
        (F::InetMerge, [ast::Value::Inet(a), ast::Value::Inet(b)]) => match a.merge(*b) {
            Some(v) => ast::Value::Inet(v),
            None => {
                return Err(Error::InvalidParameterValue(
                    "cannot merge addresses from different families".to_owned(),
                ));
            },
        },
        (F::InetSameFamily, [ast::Value::Inet(a), ast::Value::Inet(b)]) => {
            ast::Value::Bool(a.same_family(b))
        },
        // Range accessors. NULL operands already returned NULL above. An empty range has no bounds,
        // so every accessor reports the absent/false answer for it.
        (F::RangeLower, [ast::Value::Range(r)]) => {
            if r.empty {
                ast::Value::Null
            } else {
                r.lower.clone().unwrap_or(ast::Value::Null)
            }
        },
        (F::RangeUpper, [ast::Value::Range(r)]) => {
            if r.empty {
                ast::Value::Null
            } else {
                r.upper.clone().unwrap_or(ast::Value::Null)
            }
        },
        (F::RangeIsEmpty, [ast::Value::Range(r)]) => ast::Value::Bool(r.empty),
        (F::RangeLowerInc, [ast::Value::Range(r)]) => ast::Value::Bool(!r.empty && r.lower_inc),
        (F::RangeUpperInc, [ast::Value::Range(r)]) => ast::Value::Bool(!r.empty && r.upper_inc),
        (F::RangeLowerInf, [ast::Value::Range(r)]) => {
            ast::Value::Bool(!r.empty && r.lower.is_none())
        },
        (F::RangeUpperInf, [ast::Value::Range(r)]) => {
            ast::Value::Bool(!r.empty && r.upper.is_none())
        },
        // RANGE_MERGE: the smallest range covering both operands, spanning any gap. NULL operands
        // already returned NULL above; the analyzer guarantees a matching element kind, so a mismatch
        // here means the two layers disagree — report it rather than merge unlike kinds.
        (F::RangeMerge, [ast::Value::Range(a), ast::Value::Range(b)]) => {
            if a.kind != b.kind {
                return Err(Error::InvalidStatement(
                    "range_merge over operands of different element kinds".to_owned(),
                ));
            }
            ast::Value::Range(Box::new(a.merge(b)))
        },
        // BIT string functions. NULL operands already returned NULL above.
        (F::BitGetBit, [ast::Value::Bit(b), ast::Value::Int(n)]) => {
            match usize::try_from(*n).ok().and_then(|i| b.get(i)) {
                Some(&bit) => ast::Value::Int(i64::from(bit)),
                None => return Err(bit_index_out_of_range(*n, b.len())),
            }
        },
        (F::BitSetBit, [ast::Value::Bit(b), ast::Value::Int(n), ast::Value::Int(v)]) => {
            let idx = usize::try_from(*n).ok().filter(|&i| i < b.len());
            match (idx, v) {
                (Some(i), 0 | 1) => {
                    let mut bits = b.clone();
                    if let Some(slot) = bits.get_mut(i) {
                        *slot = *v == 1;
                    }
                    ast::Value::Bit(bits)
                },
                (None, _) => return Err(bit_index_out_of_range(*n, b.len())),
                (Some(_), _) => {
                    return Err(Error::Coded {
                        message: format!("new bit must be 0 or 1, got {v}"),
                        sqlstate: "22023",
                    });
                },
            }
        },
        // BYTEA get_bit/set_bit: bit `n` is numbered least-significant-first within each byte, so
        // its valid range is `0..(len*8)`. Same out-of-range and non-0/1-value errors as the BIT arms.
        (F::BitGetBit, [ast::Value::Bytes(b), ast::Value::Int(n)]) => {
            match usize::try_from(*n)
                .ok()
                .and_then(|i| crate::bit::bytea_get_bit(b, i))
            {
                Some(bit) => ast::Value::Int(i64::from(bit)),
                None => return Err(bit_index_out_of_range(*n, b.len() * 8)),
            }
        },
        (F::BitSetBit, [ast::Value::Bytes(b), ast::Value::Int(n), ast::Value::Int(v)]) => {
            let idx = usize::try_from(*n).ok().filter(|&i| i / 8 < b.len());
            match (idx, v) {
                (Some(i), 0 | 1) => ast::Value::Bytes(crate::bit::bytea_set_bit(b, i, *v == 1)),
                (None, _) => return Err(bit_index_out_of_range(*n, b.len() * 8)),
                (Some(_), _) => {
                    return Err(Error::Coded {
                        message: format!("new bit must be 0 or 1, got {v}"),
                        sqlstate: "22023",
                    });
                },
            }
        },
        // Arity/type mismatch is impossible after analysis — fall back to NULL defensively.
        _ => ast::Value::Null,
    })
}

/// `DATE_PART(field, src)` — a temporal field of `src` as a `Float` (double precision). `EXTRACT`
/// uses the exact-NUMERIC form [`extract_decimal_value`] instead. A `DATE`/timestamp gets the full
/// field set; a `TIME` only the intraday fields. An inapplicable field (e.g. `year` from a `TIME`)
/// is rejected honestly rather than returning a wrong number.
fn extract_value(field: &str, src: &ast::Value) -> Result<ast::Value, Error> {
    use ast::Value as V;
    let value = match src {
        V::Date(days) => super::clock::day_start_micros(*days)
            .and_then(|micros| crate::temporal::extract_from_micros(field, micros)),
        // A plain `timestamp`/`time` has no zone, so a zone field falls through to `None` (a loud
        // error, like the reference engine). The `tz` variants read the offset — the session zone is
        // UTC, so a `timestamptz` instant carries a zero offset.
        V::Timestamp(m) => crate::temporal::extract_from_micros(field, *m),
        V::TimestampTz(m) => {
            crate::temporal::extract_timestamptz_field(field, *m, super::statement_tz_offset_secs())
        },
        V::Time(t) => crate::temporal::extract_time_field(field, *t),
        V::TimeTz(packed) => crate::temporal::extract_timetz_field(field, *packed),
        V::Interval(iv) => crate::temporal::extract_interval_field(
            field,
            i64::from(iv.months),
            i64::from(iv.days),
            iv.micros,
        ),
        _ => return Ok(V::Null),
    };
    value.map(V::Float).ok_or_else(|| {
        Error::InvalidParameterValue(format!(
            "EXTRACT field `{field}` is not valid for this value"
        ))
    })
}

/// `EXTRACT(field FROM src)` as an exact `NUMERIC` (whereas `DATE_PART` — [`extract_value`] — is
/// double precision). NULL propagates; an inapplicable field is a loud error.
fn extract_decimal_value(field: &str, src: &ast::Value) -> Result<ast::Value, Error> {
    use ast::Value as V;
    let value = match src {
        // A DATE has no time-of-day, so its `julian` is the whole Julian-day count (an integer),
        // matching the reference engine's scale-0 result for a date (a timestamp keeps the day
        // fraction). Every other field reads the widened midnight instant.
        V::Date(days) if field == "julian" => Some(crate::numeric::Decimal {
            mantissa: i128::from(2_440_588 + *days),
            scale: 0,
        }),
        V::Date(days) => super::clock::day_start_micros(*days)
            .and_then(|micros| crate::temporal::extract_decimal_from_micros(field, micros)),
        V::Timestamp(m) => crate::temporal::extract_decimal_from_micros(field, *m),
        V::TimestampTz(m) => crate::temporal::extract_decimal_timestamptz_field(
            field,
            *m,
            super::statement_tz_offset_secs(),
        ),
        V::Time(t) => crate::temporal::extract_decimal_time_field(field, *t),
        V::TimeTz(packed) => crate::temporal::extract_decimal_timetz_field(field, *packed),
        V::Interval(iv) => crate::temporal::extract_decimal_interval_field(
            field,
            i64::from(iv.months),
            i64::from(iv.days),
            iv.micros,
        ),
        _ => return Ok(V::Null),
    };
    value.map(V::Numeric).ok_or_else(|| {
        Error::InvalidParameterValue(format!(
            "EXTRACT field `{field}` is not valid for this value"
        ))
    })
}

/// `DATE_TRUNC(field, src)` — `src` floored to the named precision, preserving its temporal type.
fn date_trunc_value(field: &str, src: &ast::Value) -> Result<ast::Value, Error> {
    use ast::Value as V;
    // A `timestamptz` truncates on the session-local wall clock (shift in, truncate, shift
    // back), so a day/hour boundary is the session zone's, not UTC's.
    let unsupported =
        || Error::InvalidParameterValue(format!("DATE_TRUNC field `{field}` is not supported"));
    let (micros, is_tz) = match src {
        V::Timestamp(m) => (*m, false),
        V::TimestampTz(m) => (*m, true),
        // A TIME truncates as the interval since midnight, so it stays a time of day.
        V::Time(t) => {
            let iv = crate::interval::Interval {
                months: 0,
                days: 0,
                micros: *t,
            };
            return iv
                .trunc(field)
                .map(|iv| V::Time(iv.micros))
                .ok_or_else(unsupported);
        },
        V::Interval(iv) => return iv.trunc(field).map(V::Interval).ok_or_else(unsupported),
        _ => return Ok(V::Null),
    };
    let shift = if is_tz { session_zone_micros() } else { 0 };
    let wall = micros.checked_add(shift).ok_or_else(timestamp_overflow)?;
    let truncated = crate::temporal::date_trunc_micros(field, wall)
        .ok_or_else(|| {
            // A field that truncates the epoch is a known one: the instant itself is out of range.
            if crate::temporal::date_trunc_micros(field, 0).is_some() {
                timestamp_overflow()
            } else {
                unsupported()
            }
        })?
        .checked_sub(shift)
        .ok_or_else(timestamp_overflow)?;
    Ok(if is_tz {
        V::TimestampTz(truncated)
    } else {
        V::Timestamp(truncated)
    })
}

/// `AGE(end, start)` → `end - start`; `AGE(value)` → current date (midnight) `- value`. The
/// result is a calendar `Interval`.
fn age_value(end: &ast::Value, start: Option<&ast::Value>) -> Result<ast::Value, Error> {
    let (end_micros, start_micros) = if let Some(start) = start {
        (temporal_to_micros(end)?, temporal_to_micros(start)?)
    } else {
        // "Today" is the session zone's calendar day (like CURRENT_DATE), at its midnight.
        let wall_now = super::clock::transaction_now_micros().saturating_add(session_zone_micros());
        let today = {
            let days = wall_now.div_euclid(super::clock::MICROS_PER_DAY);
            i32::try_from(days).unwrap_or(if days < 0 { i32::MIN } else { i32::MAX })
        };
        let today_midnight = super::clock::day_start_micros(today).ok_or_else(|| {
            Error::DatetimeOverflow("AGE(): current date out of range".to_owned())
        })?;
        (today_midnight, temporal_to_micros(end)?)
    };
    let (months, days, micros) = crate::temporal::calendar_age(end_micros, start_micros);
    Ok(ast::Value::Interval(crate::interval::Interval {
        months,
        days,
        micros,
    }))
}

/// Evaluate `<value> AT TIME ZONE <zone>`. A `TIMESTAMP` (wall-clock) is read as being in `zone` and
/// becomes the equivalent UTC `TIMESTAMPTZ` (`utc = wall - offset`); a `TIMESTAMPTZ` (a UTC instant)
/// becomes the wall-clock `TIMESTAMP` in `zone` (`wall = utc + offset`). `zone` is `UTC`/`GMT`/`Z` or a
/// fixed `±HH[:MM]` offset; a named zone with DST is rejected.
fn at_time_zone_value(value: &ast::Value, zone: &ast::Value) -> Result<ast::Value, Error> {
    use ast::Value as V;
    if matches!(value, V::Null) || matches!(zone, V::Null) {
        return Ok(V::Null);
    }
    // The east-of-UTC offset is taken from a text zone name/offset or an INTERVAL fixed offset.
    let offset = match zone {
        V::Text(zone) => zone_offset_micros(zone).ok_or_else(|| {
            Error::Unsupported(format!(
                "AT TIME ZONE only supports UTC and ±HH[:MM] offsets, not the named zone `{zone}`"
            ))
        })?,
        V::Interval(iv) => interval_zone_offset_micros(iv)?,
        other => {
            return Err(Error::FunctionArgs(format!(
                "AT TIME ZONE requires a text or INTERVAL zone, got {:?}",
                runtime_type(other)
            )));
        },
    };
    match value {
        // A naive wall-clock time in `zone` → the UTC instant.
        V::Timestamp(t) => t
            .checked_sub(offset)
            .map(V::TimestampTz)
            .ok_or(Error::IntegerOutOfRange),
        // A UTC instant → the wall-clock time in `zone`.
        V::TimestampTz(t) => t
            .checked_add(offset)
            .map(V::Timestamp)
            .ok_or(Error::IntegerOutOfRange),
        other => Err(Error::FunctionArgs(format!(
            "AT TIME ZONE requires a TIMESTAMP or TIMESTAMPTZ value, got {:?}",
            runtime_type(other)
        ))),
    }
}

/// The session time zone's east-of-UTC shift in microseconds — added to a `timestamptz` UTC
/// instant to obtain the session-local wall clock that every calendar-reading operation (cast,
/// `EXTRACT`, `DATE_TRUNC`, `TO_CHAR`, `AGE`, the niladic clock functions) observes.
fn session_zone_micros() -> i64 {
    super::statement_tz_offset_secs() * 1_000_000
}

/// The east-of-UTC offset in microseconds for an `AT TIME ZONE` zone string: `0` for `UTC`/`GMT`/`Z`
/// (case-insensitive), else the offset of the fixed-offset zone the string names, or `None` for a
/// named DST zone (which would need a time-zone database).
///
/// The reference engine uses the **POSIX** sign convention for a fixed-offset *string* here, which is the **opposite**
/// of ISO 8601: `'+05:00'` names a zone five hours *west* of UTC (UTC−5), not east. So the ISO-parsed
/// offset is negated to give the zone's true east-of-UTC offset, matching the reference engine.
fn zone_offset_micros(zone: &str) -> Option<i64> {
    let z = zone.trim();
    if z.eq_ignore_ascii_case("utc") || z.eq_ignore_ascii_case("gmt") || z.eq_ignore_ascii_case("z")
    {
        return Some(0);
    }
    crate::temporal::parse_zone_offset(z).map(|iso_offset| -iso_offset)
}

/// The east-of-UTC offset in microseconds for an `AT TIME ZONE INTERVAL '...'` fixed offset. Unlike a
/// text offset, the INTERVAL form uses the **ISO** sign — `INTERVAL '5 hours'` is UTC+5 — so the
/// interval's day+time span is the offset directly (no negation). A day counts as 24 hours here. A
/// months component has no fixed length, so it is rejected rather than guessed.
fn interval_zone_offset_micros(iv: &crate::interval::Interval) -> Result<i64, Error> {
    if iv.months != 0 {
        return Err(Error::InvalidParameterValue(
            "AT TIME ZONE INTERVAL offset must not contain a months component (ambiguous length)"
                .to_owned(),
        ));
    }
    i64::from(iv.days)
        .checked_mul(super::clock::MICROS_PER_DAY)
        .and_then(|day_micros| day_micros.checked_add(iv.micros))
        .ok_or(Error::IntegerOutOfRange)
}

/// Microseconds since the epoch for a temporal value (a `DATE` is taken at midnight).
fn temporal_to_micros(v: &ast::Value) -> Result<i64, Error> {
    use ast::Value as V;
    match v {
        V::Date(days) => super::clock::day_start_micros(*days)
            .ok_or_else(|| Error::DatetimeOverflow("AGE(): date out of range".to_owned())),
        V::Timestamp(m) => Ok(*m),
        // An instant is read on the session-local wall clock — AGE compares calendar fields.
        V::TimestampTz(m) => m
            .checked_add(session_zone_micros())
            .ok_or_else(timestamp_overflow),
        _ => Err(Error::FunctionArgs(
            "AGE() requires a date or timestamp argument".to_owned(),
        )),
    }
}

/// `TO_CHAR(value, fmt)` — render a temporal `value` per `fmt`. A `DATE` is rendered from
/// midnight; a `TIME` from the 1970-01-01 epoch date plus its time of day.
fn to_char_value(value: &ast::Value, fmt: &str) -> ast::Value {
    use ast::Value as V;
    // An interval is read field-wise (years/months/days + the time carried by its micros), not as an
    // instant, so it has its own formatter.
    if let V::Interval(iv) = value {
        return V::Text(crate::temporal::format_interval_with_pattern(
            i64::from(iv.months),
            i64::from(iv.days),
            iv.micros,
            fmt,
        ));
    }
    // An instant, and a date (read as midnight in the session's zone), render in that zone.
    let zone = crate::temporal::RenderZone::for_setting(
        super::current_timezone_setting().as_deref(),
        super::statement_tz_offset_secs(),
    );
    let (micros, zone) = match value {
        V::Date(days) => (super::clock::day_start_micros(*days), Some(zone)),
        V::Timestamp(m) => (Some(*m), None),
        // An instant renders its session-local wall-clock fields.
        V::TimestampTz(m) => (Some(m.saturating_add(session_zone_micros())), Some(zone)),
        V::Time(t) => (Some(*t), None),
        _ => (None, None),
    };
    micros.map_or(V::Null, |m| {
        V::Text(crate::temporal::format_with_zone(m, fmt, zone))
    })
}

/// One position of a `TO_CHAR` numeric picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumSlot {
    /// `9` — a digit position left blank when it has no digit to show.
    Digit9,
    /// `0` — a digit position that forces zero-fill from itself rightward, so `0999` renders `1` as
    /// `0001` while `9909` renders it as `  01`.
    Digit0,
    /// `,` or `G` — a group separator. It prints only when some digit position to its left does.
    Group,
}

impl NumSlot {
    const fn is_digit(self) -> bool {
        matches!(self, Self::Digit9 | Self::Digit0)
    }
}

/// Where an `S` anchored-sign appears in a `TO_CHAR` numeric picture. An anchored sign always prints
/// a `+` or `-` (never a blank for a positive), unlike the default floating sign.
#[derive(PartialEq, Eq, Clone, Copy)]
enum SignMode {
    /// No `S`: the sign is the default floating column (`-` for a negative, a blank otherwise).
    None,
    /// `S` before the digits (`S999`): an always-printed sign floating to just before the first digit.
    Leading,
    /// `S` after the digits (`999S`): an always-printed sign appended after the number.
    Trailing,
}

/// A parsed `TO_CHAR` numeric picture: the positions before and after the decimal point, whether the
/// picture had a decimal point at all, whether `FM` (fill mode) was requested, and where an `S`
/// anchored sign sits.
struct NumFormat {
    int: Vec<NumSlot>,
    frac: Vec<NumSlot>,
    has_point: bool,
    fill: bool,
    sign: SignMode,
}

/// `TO_CHAR(numeric, fmt)`: render a number through a digit-picture format.
///
/// Supported picture characters: `9` (a digit whose leading positions are suppressed to spaces),
/// `0` (a digit position that forces zero-fill from itself rightward), `.` / `D` (the decimal
/// point), `,` / `G` (a group separator), `S` (an anchored sign), and the `FM` prefix (fill mode).
/// The value is rounded to the fractional picture width. Without `S` the sign is a reserved leading
/// column that *floats* to just before the first shown digit — `-` for a negative, a space otherwise
/// (so `to_char(-0.1, '99.99')` is `'  -.10'`). An `S` before the digits (`S999`) floats an
/// always-printed `+`/`-` the same way; an `S` after the digits (`999S`) appends the sign after the
/// number. An integer part too wide for its positions renders as `#` fill. Fill mode drops the
/// padding: the leading blanks (sign column included, when positive) and the fraction's trailing
/// zeros in `9` positions. Any other format character (`MI`, `PR`, `$`, …) is rejected rather than
/// silently mis-formatted; those forms are a later increment.
///
/// The group and decimal separators are `,` and `.`: this engine has no `lc_numeric` to vary them by.
fn to_char_numeric(value: &ast::Value, fmt: &str) -> Result<ast::Value, Error> {
    use ast::Value as V;
    let dec = match value {
        V::Int(i) => crate::numeric::Decimal::from_i64(*i),
        V::Numeric(d) => *d,
        V::Float(f) => crate::numeric::from_f64_text(*f).ok_or_else(|| {
            Error::InvalidParameterValue(
                "to_char(): a non-finite number has no formatted form".to_owned(),
            )
        })?,
        // NULL (and any non-number, which the analyzer rejects) formats to NULL.
        _ => return Ok(V::Null),
    };
    let format = parse_numeric_format(fmt)?;
    let frac_n = format.frac.iter().filter(|s| s.is_digit()).count();
    let int_n = format.int.iter().filter(|s| s.is_digit()).count();
    if int_n == 0 && frac_n == 0 {
        return Err(Error::InvalidParameterValue(format!(
            "to_char(): numeric format `{fmt}` has no digit positions"
        )));
    }
    // Round/scale the value to the fractional picture width, then split its digits into the integer
    // and fractional parts.
    let scaled = dec
        .rescale(u8::try_from(frac_n).map_err(|_| Error::IntegerOutOfRange)?)
        .ok_or(Error::IntegerOutOfRange)?;
    let neg = scaled.mantissa < 0;
    let mut all_digits = scaled.mantissa.unsigned_abs().to_string();
    // Guarantee at least `frac_n + 1` digits so the split always yields a fractional slice (and a
    // placeholder integer `0` for a value `< 1`, stripped below).
    while all_digits.len() <= frac_n {
        all_digits.insert(0, '0');
    }
    let split = all_digits.len() - frac_n;
    let (int_digits, frac_digits) = all_digits.split_at(split);
    // A value `< 1` has no integer digit to show — drop the placeholder `0` so the sign floats to
    // the decimal point (matching `to_char(-0.1, '99.99')` = `'  -.10'`).
    let int_digits = int_digits.trim_start_matches('0');

    // How many fraction positions survive: fill mode drops the trailing zeros that sit in `9`
    // positions, so `to_char(1.00, 'FM9999.99')` is `1.` while `'FM9999.09'` keeps `1.0`.
    let frac_kept = if format.fill {
        fill_mode_frac_len(&format.frac, frac_digits)
    } else {
        format.frac.len()
    };
    // With nothing at all left to show — no integer digit and no surviving fraction digit — the
    // number renders as a single `0` rather than an empty field: `to_char(0, '9999')` is `    0`.
    let int_digits = if int_digits.is_empty() && frac_kept == 0 {
        "0"
    } else {
        int_digits
    };
    // A picture with no integer digit position cannot show an integer part at all, so it always
    // overflows — the reference engine renders `to_char(0.5, '.99')` as ` .##`.
    let overflow = int_n == 0 || int_digits.len() > int_n;

    let mut out = numeric_integer_area(int_digits, &format.int, neg, overflow, format.sign);
    if format.has_point && !format.frac.is_empty() {
        out.push('.');
        // On overflow the fraction is `#` fill too, and fill mode does not trim it away.
        let kept = if overflow {
            format.frac.len()
        } else {
            frac_kept
        };
        let mut digits = frac_digits.chars();
        for slot in format.frac.iter().take(kept) {
            match slot {
                NumSlot::Group => out.push(','),
                _ if overflow => out.push('#'),
                _ => out.push(digits.next().unwrap_or('0')),
            }
        }
    }
    if format.fill {
        // Fill mode drops the reserved padding, the sign column included when the sign is a space.
        out = out.trim_start_matches(' ').to_owned();
    }
    // A trailing `S` appends its always-printed sign after the number (fraction and padding included).
    if format.sign == SignMode::Trailing {
        out.push(if neg { '-' } else { '+' });
    }
    Ok(V::Text(out))
}

/// How many of `slots` fill mode keeps, given the fraction's `digits`: trailing `9` positions
/// holding a `0` are dropped, and a `0` position, a group separator or a non-zero digit stops the
/// trim. Digits are consumed by digit slots only, so a group separator does not shift the pairing.
fn fill_mode_frac_len(slots: &[NumSlot], digits: &str) -> usize {
    // Pair each slot with the digit it renders (a group separator renders no digit).
    let mut chars = digits.chars();
    let rendered: Vec<Option<char>> = slots
        .iter()
        .map(|slot| slot.is_digit().then(|| chars.next().unwrap_or('0')))
        .collect();
    let mut kept = slots.len();
    while kept > 0 {
        let i = kept - 1;
        match (slots.get(i), rendered.get(i).copied().flatten()) {
            (Some(NumSlot::Digit9), Some('0')) => kept -= 1,
            _ => break,
        }
    }
    kept
}

/// Parse a `TO_CHAR` numeric picture. `FM` (in either case) is a modifier rather than a position;
/// a second decimal point, or any character outside the supported set, is rejected.
fn parse_numeric_format(fmt: &str) -> Result<NumFormat, Error> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut format = NumFormat {
        int: Vec::new(),
        frac: Vec::new(),
        has_point: false,
        fill: false,
        sign: SignMode::None,
    };
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        i += 1;
        // `FM` is a two-character prefix modifier, not a picture position.
        if matches!(ch, 'F' | 'f') && matches!(chars.get(i), Some('M' | 'm')) {
            format.fill = true;
            i += 1;
            continue;
        }
        // `S` is an anchored sign, not a digit position: leading when no digit has been seen yet,
        // trailing otherwise. At most one is allowed.
        if matches!(ch, 'S' | 's') {
            if format.sign != SignMode::None {
                return Err(Error::InvalidParameterValue(
                    "to_char(): a numeric format may have only one `S` sign".to_owned(),
                ));
            }
            format.sign = if format.int.is_empty() && !format.has_point && format.frac.is_empty() {
                SignMode::Leading
            } else {
                SignMode::Trailing
            };
            continue;
        }
        let slot = match ch {
            '9' => NumSlot::Digit9,
            '0' => NumSlot::Digit0,
            ',' | 'G' | 'g' => NumSlot::Group,
            '.' | 'D' | 'd' => {
                if format.has_point {
                    return Err(Error::InvalidParameterValue(
                        "to_char(): a numeric format may have only one decimal point".to_owned(),
                    ));
                }
                format.has_point = true;
                continue;
            },
            other => {
                return Err(Error::InvalidParameterValue(format!(
                    "to_char(): unsupported numeric format character `{other}` \
                     (supported: `9`, `0`, `.`, `D`, `,`, `G`, `S`, `FM`)"
                )));
            },
        };
        if format.has_point {
            format.frac.push(slot);
        } else {
            format.int.push(slot);
        }
    }
    Ok(format)
}

/// Render the sign + integer part of a `TO_CHAR` number: a digit field as wide as `slots` (real
/// digits right-aligned, positions from the leftmost `0` rightward forced to `0`, a `9` position
/// left blank when unused) preceded by a floating sign column. The sign sits just before the first
/// shown character (or at the far right, next to the decimal point, when the integer part is
/// entirely blank). On overflow every digit position is `#`.
///
/// A group separator prints only when some position to its *left* prints something — so `9,999`
/// renders `12` as `   12` (no stray comma) but `1234` as `1,234`, and `0,000` renders `123` as
/// `0,123` because the forced `0` counts as printed.
///
/// The floating sign column depends on `sign`: the default (`SignMode::None`) is `-` for a negative
/// and a blank otherwise; `SignMode::Leading` (an `S` before the digits) always prints `+`/`-`; and
/// `SignMode::Trailing` (an `S` after the digits) prints no leading sign here — the caller appends it.
fn numeric_integer_area(
    int_digits: &str,
    slots: &[NumSlot],
    neg: bool,
    overflow: bool,
    sign: SignMode,
) -> String {
    let sign = match sign {
        SignMode::Trailing => None,
        SignMode::Leading => Some(if neg { '-' } else { '+' }),
        SignMode::None => Some(if neg { '-' } else { ' ' }),
    };
    // The leftmost `0` position: from there rightward an unused digit position renders `0`.
    let zero_from = slots.iter().position(|s| *s == NumSlot::Digit0);
    // Right-to-left over the digit positions, consuming the real digits from their right end.
    let mut field: Vec<char> = vec![' '; slots.len()];
    let mut digits = int_digits.chars().rev();
    for ((i, slot), cell) in slots.iter().enumerate().zip(field.iter_mut()).rev() {
        if !slot.is_digit() {
            continue; // a group separator, resolved in the left-to-right pass below
        }
        *cell = if overflow {
            '#'
        } else if let Some(d) = digits.next() {
            d
        } else if zero_from.is_some_and(|z| i >= z) {
            '0'
        } else {
            ' '
        };
    }
    // Left to right: a group separator prints only once something to its left has printed.
    let mut printed = false;
    for (slot, cell) in slots.iter().zip(field.iter_mut()) {
        if *slot == NumSlot::Group {
            *cell = if printed { ',' } else { ' ' };
        } else if *cell != ' ' {
            printed = true;
        }
    }
    // Float the sign to just before the first non-blank position (or the far right if all blank).
    // A trailing `S` reserves no leading column here — the caller appends the sign after the number.
    let Some(sign) = sign else {
        return field.into_iter().collect();
    };
    let first_sig = field.iter().position(|&c| c != ' ').unwrap_or(field.len());
    let mut s = String::with_capacity(field.len() + 1);
    s.extend(field.iter().take(first_sig));
    s.push(sign);
    s.extend(field.iter().skip(first_sig));
    s
}

/// `TO_DATE(text, fmt)` — parse `text` per `fmt` into a `DATE`. A mismatch is an honest
/// [`Error::InvalidValue`] rather than a wrong or NULL result.
fn to_date_value(text: &str, fmt: &str) -> Result<ast::Value, Error> {
    let micros =
        crate::temporal::parse_with_pattern(text, fmt).ok_or_else(|| Error::InvalidValue {
            ty: nusadb_core::ColumnType::Date,
            value: text.to_owned(),
        })?;
    let days = i32::try_from(micros.div_euclid(super::clock::MICROS_PER_DAY)).map_err(|_| {
        Error::InvalidValue {
            ty: nusadb_core::ColumnType::Date,
            value: text.to_owned(),
        }
    })?;
    Ok(ast::Value::Date(days))
}

/// `TO_TIMESTAMP(text, fmt)` — parse `text` per `fmt` into a `TIMESTAMPTZ`: the parsed wall time
/// is read as being in the session zone, matching the reference engine.
fn to_timestamp_value(text: &str, fmt: &str) -> Result<ast::Value, Error> {
    let micros =
        crate::temporal::parse_with_pattern(text, fmt).ok_or_else(|| Error::InvalidValue {
            ty: nusadb_core::ColumnType::TimestampTz,
            value: text.to_owned(),
        })?;
    micros
        .checked_sub(session_zone_micros())
        .map(ast::Value::TimestampTz)
        .ok_or_else(timestamp_overflow)
}

/// `to_timestamp(epoch_seconds)` — a UNIX epoch (seconds since 1970-01-01 UTC, fractional allowed)
/// as a `TIMESTAMPTZ`. Integer seconds are exact; a `FLOAT`/`NUMERIC` is scaled to micros
/// and rounded half-away-from-zero. Overflow of the micro range is rejected, not wrapped.
fn to_timestamp_epoch(secs: &ast::Value) -> Result<ast::Value, Error> {
    const MICROS_PER_SEC: i64 = 1_000_000;
    fn overflow() -> Error {
        Error::DatetimeOverflow("to_timestamp(): epoch is out of range".to_owned())
    }
    // Scale fractional seconds to micros, rounding half-away-from-zero, and reject any value outside
    // the representable `[i64::MIN, 2^63)` micro range rather than saturating to a wrong instant.
    fn from_secs_f64(v: f64) -> Result<i64, Error> {
        let scaled = (v * MICROS_PER_SEC as f64).round();
        if !scaled.is_finite() || scaled < i64::MIN as f64 || scaled >= 9_223_372_036_854_775_808.0
        {
            return Err(overflow());
        }
        #[allow(
            clippy::cast_possible_truncation,
            reason = "range-checked to [i64::MIN, 2^63) above"
        )]
        Ok(scaled as i64)
    }
    let micros = match secs {
        ast::Value::Int(s) => s.checked_mul(MICROS_PER_SEC).ok_or_else(overflow)?,
        ast::Value::Float(f) => from_secs_f64(*f)?,
        ast::Value::Numeric(d) => from_secs_f64(d.to_f64())?,
        // NULL and any non-numeric argument (the analyzer rejects the latter) propagate NULL.
        _ => return Ok(ast::Value::Null),
    };
    Ok(ast::Value::TimestampTz(micros))
}

/// `TO_NUMBER(text, format)`: parse a formatted number into a `NUMERIC`.
///
/// The format string declares intent but is read leniently: the value is recovered by scanning
/// `text` for its digits, sign, and decimal point while ignoring group separators, currency symbols,
/// spaces, and padding. `.` is the decimal point and `,` the group separator (default locale); a
/// leading/trailing `-`, or surrounding `<`/`(` of the `PR`/parenthesised-negative forms, makes the
/// result negative. Text with no digits is rejected.
fn to_number_value(text: &str) -> Result<ast::Value, Error> {
    let invalid = || Error::InvalidValue {
        ty: nusadb_core::ColumnType::Numeric {
            precision: 0,
            scale: 0,
        },
        value: text.to_owned(),
    };
    let mut digits = String::with_capacity(text.len());
    let mut seen_dot = false;
    let mut negative = false;
    for c in text.chars() {
        match c {
            '0'..='9' => digits.push(c),
            '.' if !seen_dot => {
                seen_dot = true;
                digits.push('.');
            },
            '-' | '<' | '(' => negative = true,
            // Group separators, currency, padding, sign-plus, and the closing `>`/`)` are ignored.
            _ => {},
        }
    }
    if !digits.bytes().any(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let decimal = crate::numeric::Decimal::parse(&digits).ok_or_else(invalid)?;
    Ok(ast::Value::Numeric(if negative {
        decimal.neg()
    } else {
        decimal
    }))
}

/// Compile `pattern` with standard regex flag characters: `i` (case-insensitive), `m` (multi-line), `s`
/// (`.` matches newline), `x` (ignore whitespace), and `g` (replace all — only meaningful for
/// `REGEXP_REPLACE`). Returns the compiled regex and whether `g` was set. An unsupported flag or a
/// malformed pattern surfaces as [`Error::InvalidRegex`] (a user error, not a panic).
fn compile_regex(pattern: &str, flags: &str) -> Result<(regex::Regex, bool), Error> {
    let mut builder = regex::RegexBuilder::new(pattern);
    let mut global = false;
    // The reference engine's DEFAULT is non-newline-sensitive: `.` matches a newline and `^`/`$`
    // anchor only at the ends of the string. Rust's `regex` defaults `.` the other way, so this is
    // set explicitly. The newline-sensitivity flags override it exactly as the reference engine does:
    //   n / m → newline-sensitive: `.` stops at `\n`, and `^`/`$` match at line boundaries
    //   s     → `.` matches `\n`, `^`/`$` only at the string ends (the explicit default)
    //   p     → `.` stops at `\n`, `^`/`$` only at the string ends (partial)
    //   w     → `.` matches `\n`, `^`/`$` match at line boundaries (inverse-partial)
    let mut dot_matches_newline = true;
    let mut line_anchors = false;
    for f in flags.chars() {
        match f {
            'i' => {
                builder.case_insensitive(true);
            },
            'c' => {
                builder.case_insensitive(false);
            },
            'n' | 'm' => {
                dot_matches_newline = false;
                line_anchors = true;
            },
            's' => {
                dot_matches_newline = true;
                line_anchors = false;
            },
            'p' => {
                dot_matches_newline = false;
                line_anchors = false;
            },
            'w' => {
                dot_matches_newline = true;
                line_anchors = true;
            },
            'x' => {
                builder.ignore_whitespace(true);
            },
            'g' => global = true,
            other => return Err(Error::InvalidRegex(format!("unsupported flag '{other}'"))),
        }
    }
    builder.dot_matches_new_line(dot_matches_newline);
    builder.multi_line(line_anchors);
    let re = builder
        .build()
        .map_err(|e| Error::InvalidRegex(e.to_string()))?;
    Ok((re, global))
}

/// Translate a standard replacement string into the `regex` crate's syntax: `\1`..`\9` and `\&`
/// become `${N}` group references, `\\` a literal backslash, any other `\x` the bare `x`, and a
/// literal `$` is escaped to `$$` so it is not read as a group reference.
fn translate_replacement(replacement: &str) -> String {
    let mut out = String::with_capacity(replacement.len());
    let mut chars = replacement.chars();
    while let Some(c) = chars.next() {
        match c {
            '$' => out.push_str("$$"),
            '\\' => match chars.next() {
                Some(d) if d.is_ascii_digit() => {
                    out.push_str("${");
                    out.push(d);
                    out.push('}');
                },
                Some('&') => out.push_str("${0}"),
                Some(other) => out.push(other),
                None => out.push('\\'),
            },
            other => out.push(other),
        }
    }
    out
}

/// `REGEXP_REPLACE(s, pattern, replacement [, flags])` — replace the first match (or all with the
/// `g` flag) of `pattern` in `s`, honouring `\1`..`\9`/`\&` backreferences.
fn regexp_replace(
    source: &str,
    pattern: &str,
    replacement: &str,
    flags: &str,
) -> Result<String, Error> {
    let (re, global) = compile_regex(pattern, flags)?;
    let repl = translate_replacement(replacement);
    let out = if global {
        re.replace_all(source, repl.as_str())
    } else {
        re.replace(source, repl.as_str())
    };
    Ok(out.into_owned())
}

/// `SUBSTRING(s FROM 'pattern')` — the POSIX-regex form: the first capture
/// group of the first match when the pattern has capture groups (a non-participating group is
/// `NULL`), otherwise the whole first match; `NULL` when there is no match.
fn substring_regex(source: &str, pattern: &str) -> Result<ast::Value, Error> {
    let (re, _global) = compile_regex(pattern, "")?;
    Ok(re.captures(source).map_or(ast::Value::Null, |caps| {
        if re.captures_len() > 1 {
            caps.get(1).map_or(ast::Value::Null, |m| {
                ast::Value::Text(m.as_str().to_owned())
            })
        } else {
            ast::Value::Text(
                caps.get(0)
                    .map_or_else(String::new, |m| m.as_str().to_owned()),
            )
        }
    }))
}

/// `REGEXP_MATCH(s, pattern [, flags])` — the first match's capture groups as `TEXT[]` (or the whole
/// match when the pattern has no groups; non-participating groups become `NULL`), or `NULL` if there
/// is no match.
fn regexp_match(source: &str, pattern: &str, flags: &str) -> Result<ast::Value, Error> {
    let (re, _global) = compile_regex(pattern, flags)?;
    Ok(re
        .captures(source)
        .map_or(ast::Value::Null, |caps| captures_to_text_array(&re, &caps)))
}

/// One regex match's capture groups as a `TEXT[]` value: the whole match when the pattern has no
/// capture groups, otherwise one element per group with a non-participating group as `NULL`. Shared
/// by `REGEXP_MATCH` (scalar) and `REGEXP_MATCHES` (set-returning).
fn captures_to_text_array(re: &regex::Regex, caps: &regex::Captures) -> ast::Value {
    let elems: Vec<ast::Value> = if re.captures_len() <= 1 {
        // No explicit capture groups → the whole match is the single element.
        vec![ast::Value::Text(
            caps.get(0)
                .map_or_else(String::new, |m| m.as_str().to_owned()),
        )]
    } else {
        (1..re.captures_len())
            .map(|i| {
                caps.get(i).map_or(ast::Value::Null, |m| {
                    ast::Value::Text(m.as_str().to_owned())
                })
            })
            .collect()
    };
    ast::Value::Array(elems)
}

/// `REGEXP_MATCHES(s, pattern [, flags])` — the set-returning form of `REGEXP_MATCH`: one `TEXT[]` row
/// per match's capture groups. With the `g` flag every non-overlapping match is returned; without it
/// only the first match (0 or 1 rows). No match yields no rows.
pub(super) fn regexp_all_matches(
    source: &str,
    pattern: &str,
    flags: &str,
) -> Result<Vec<ast::Value>, Error> {
    let (re, global) = compile_regex(pattern, flags)?;
    if global {
        Ok(re
            .captures_iter(source)
            .map(|caps| captures_to_text_array(&re, &caps))
            .collect())
    } else {
        Ok(re
            .captures(source)
            .map(|caps| captures_to_text_array(&re, &caps))
            .into_iter()
            .collect())
    }
}

/// `REGEXP_LIKE(s, pattern [, flags])` — whether `pattern` matches anywhere in `s`.
fn regexp_like(source: &str, pattern: &str, flags: &str) -> Result<bool, Error> {
    let (re, _global) = compile_regex(pattern, flags)?;
    Ok(re.is_match(source))
}

/// `regexp_count(string, pattern [, start [, flags]])` — how many times `pattern` matches in
/// `string` from character position `start` (1-based, default 1). Matches are non-overlapping.
/// `start` below 1 is a hard error; a `start` past the end counts zero. Counts characters, not bytes.
fn regexp_count(source: &str, pattern: &str, start: i64, flags: &str) -> Result<i64, Error> {
    if start < 1 {
        return Err(Error::InvalidParameterValue(format!(
            "invalid value for parameter \"start\": {start}"
        )));
    }
    let (re, _global) = compile_regex(pattern, flags)?;
    let start_char = usize::try_from(start - 1).unwrap_or(usize::MAX);
    let byte_off = if start_char == 0 {
        0
    } else {
        match source.char_indices().nth(start_char) {
            Some((b, _)) => b,
            None => return Ok(0),
        }
    };
    let hay = source.get(byte_off..).unwrap_or("");
    Ok(i64::try_from(re.find_iter(hay).count()).unwrap_or(i64::MAX))
}

/// `regexp_instr(string, pattern [, start [, N [, endoption [, flags [, subexpr]]]]])` — the 1-based
/// character position of the `N`-th match of `pattern` (from character position `start`), or `0` if
/// there is none. `endoption` `0` (default) returns the position of the match's first character; `1`
/// returns the position just after its last character. `subexpr` locates a capture group instead of
/// the whole match (see [`subexpr_group`]); a group that does not participate yields `0`. `start`,
/// `N` below 1, `endoption` outside {0,1}, and `subexpr` below 0 are hard errors. Counts characters,
/// not bytes.
fn regexp_instr(
    source: &str,
    pattern: &str,
    start: i64,
    n: i64,
    endoption: i64,
    flags: &str,
    subexpr: i64,
) -> Result<i64, Error> {
    if start < 1 {
        return Err(Error::InvalidParameterValue(format!(
            "invalid value for parameter \"start\": {start}"
        )));
    }
    if n < 1 {
        return Err(Error::InvalidParameterValue(format!(
            "invalid value for parameter \"n\": {n}"
        )));
    }
    if endoption != 0 && endoption != 1 {
        return Err(Error::InvalidParameterValue(format!(
            "invalid value for parameter \"endoption\": {endoption}"
        )));
    }
    if subexpr < 0 {
        return Err(Error::InvalidParameterValue(format!(
            "invalid value for parameter \"subexpr\": {subexpr}"
        )));
    }
    let (re, _global) = compile_regex(pattern, flags)?;
    let start_char = usize::try_from(start - 1).unwrap_or(usize::MAX);
    let byte_off = if start_char == 0 {
        0
    } else {
        match source.char_indices().nth(start_char) {
            Some((b, _)) => b,
            None => return Ok(0),
        }
    };
    let hay = source.get(byte_off..).unwrap_or("");
    let nth = usize::try_from(n - 1).unwrap_or(usize::MAX);
    let Some(caps) = re.captures_iter(hay).nth(nth) else {
        return Ok(0);
    };
    let Some(m) = caps.get(subexpr_group(subexpr, &re)) else {
        return Ok(0);
    };
    // `endoption` 1 reports the character just past the match; the byte offset is a valid boundary.
    let target = if endoption == 1 { m.end() } else { m.start() };
    // The position is absolute in `source`: characters skipped by `start` plus characters before the
    // target byte within `hay`, made 1-based.
    let chars_before =
        start_char.saturating_add(hay.get(..target).map_or(0, |p| p.chars().count()));
    Ok(i64::try_from(chars_before)
        .unwrap_or(i64::MAX)
        .saturating_add(1))
}

/// Split `s` on the literal separator `sep` — the shared core of `STRING_TO_ARRAY` and the
/// set-returning `STRING_TO_TABLE`. An empty separator yields a single piece holding `s`.
pub(super) fn split_on_literal(s: &str, sep: &str) -> Vec<String> {
    if sep.is_empty() {
        vec![s.to_owned()]
    } else {
        s.split(sep).map(str::to_owned).collect()
    }
}

/// `STRING_TO_ARRAY(s, delim)` → `TEXT[]`. Unlike most functions this is not NULL-strict on the
/// delimiter, matching the reference engine:
///   * a NULL string yields NULL;
///   * an empty string yields an empty array (regardless of delimiter);
///   * a NULL delimiter splits into individual characters;
///   * an empty delimiter yields the whole string as a single element;
///   * otherwise the string is split on the literal delimiter.
fn eval_string_to_array(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    use ast::Value::Text;
    let (Some(s_expr), Some(delim_expr)) = (args.first(), args.get(1)) else {
        return Err(Error::FunctionArgs(
            "string_to_array() expects 2 argument(s)".to_owned(),
        ));
    };
    let s = match eval(s_expr, row)? {
        ast::Value::Null => return Ok(ast::Value::Null),
        Text(s) => s,
        other => crate::display::value_text(&other),
    };
    // An empty input string yields an empty array, whatever the delimiter is (even NULL).
    if s.is_empty() {
        return Ok(ast::Value::Array(Vec::new()));
    }
    let pieces: Vec<String> = match eval(delim_expr, row)? {
        // NULL delimiter → split into individual characters.
        ast::Value::Null => s.chars().map(|c| c.to_string()).collect(),
        Text(delim) => split_on_literal(&s, &delim),
        other => split_on_literal(&s, &crate::display::value_text(&other)),
    };
    Ok(ast::Value::Array(pieces.into_iter().map(Text).collect()))
}

/// `parse_ident(input, strict)` — split a qualified identifier into its parts as a `TEXT[]`.
///
/// Dot-separated parts are parsed left to right. An unquoted part starts with a letter or underscore
/// and continues with letters, digits, underscore or dollar, folded to lowercase; a double-quoted
/// part keeps its case and treats a doubled quote as an embedded quote. Whitespace around parts and
/// dots is ignored. A malformed part (or a dot with nothing after it) is a loud error, and in
/// `strict` mode trailing text after the last identifier is an error too, otherwise it is ignored.
fn parse_ident_value(input: &str, strict: bool) -> Result<ast::Value, Error> {
    let bad = || Error::Coded {
        message: format!("string is not a valid identifier: \"{input}\""),
        sqlstate: "42602",
    };
    let chars: Vec<char> = input.chars().collect();
    let mut pos = 0;
    let mut parts: Vec<ast::Value> = Vec::new();
    let skip_ws = |pos: &mut usize| {
        while chars.get(*pos).is_some_and(|c| c.is_whitespace()) {
            *pos += 1;
        }
    };
    loop {
        skip_ws(&mut pos);
        match chars.get(pos) {
            Some('"') => {
                pos += 1;
                let mut part = String::new();
                loop {
                    let c = *chars.get(pos).ok_or_else(bad)?;
                    pos += 1;
                    if c == '"' {
                        if chars.get(pos) == Some(&'"') {
                            part.push('"');
                            pos += 1;
                        } else {
                            break;
                        }
                    } else {
                        part.push(c);
                    }
                }
                // A quoted identifier must not be empty, matching the reference engine.
                if part.is_empty() {
                    return Err(bad());
                }
                parts.push(ast::Value::Text(part));
            },
            Some(&c) if c.is_alphabetic() || c == '_' => {
                let mut part = String::new();
                while let Some(&c) = chars.get(pos) {
                    if c.is_alphanumeric() || c == '_' || c == '$' {
                        part.extend(c.to_lowercase());
                        pos += 1;
                    } else {
                        break;
                    }
                }
                parts.push(ast::Value::Text(part));
            },
            _ => return Err(bad()),
        }
        skip_ws(&mut pos);
        if chars.get(pos) == Some(&'.') {
            pos += 1;
            continue;
        }
        break;
    }
    // Trailing content after the final identifier is an error only in strict mode.
    if strict && pos < chars.len() {
        return Err(bad());
    }
    Ok(ast::Value::Array(parts))
}

/// Collect the text path elements of a `jsonb_extract_path[_text]` call into `&str` slices for
/// [`crate::json::get_path`]. NULL elements are already filtered by the null-strict collection, and
/// the analyzer requires each element to be text, so any non-text value here is skipped defensively.
fn json_path_parts(path: &[ast::Value]) -> Vec<&str> {
    path.iter()
        .filter_map(|v| match v {
            ast::Value::Text(s) => Some(s.as_str()),
            _ => None,
        })
        .collect()
}

/// `REGEXP_SUBSTR(s, pattern [, flags])` — the first substring of `s` matching `pattern`, or `NULL`
/// if there is no match.
/// `regexp_substr(string, pattern [, start [, N [, flags [, subexpr]]]])` — the substring matched by
/// `pattern`, following the reference engine's signature (verified against a live truth table):
/// `start` is the 1-based character position to begin searching (default 1), `N` is
/// which occurrence to return (1-based, default 1), `flags` tunes matching, and `subexpr` selects a
/// capture group (0 = the whole match, the default). `start` and `N` below 1 are hard errors, the
/// `g` (global) flag is rejected, and a non-existent occurrence / capture group yields NULL.
fn regexp_substr(
    source: &str,
    pattern: &str,
    start: i64,
    n: i64,
    flags: &str,
    subexpr: i64,
) -> Result<ast::Value, Error> {
    if start < 1 {
        return Err(Error::InvalidParameterValue(format!(
            "invalid value for parameter \"start\": {start}"
        )));
    }
    if n < 1 {
        return Err(Error::InvalidParameterValue(format!(
            "invalid value for parameter \"n\": {n}"
        )));
    }
    if subexpr < 0 {
        return Err(Error::InvalidParameterValue(format!(
            "invalid value for parameter \"subexpr\": {subexpr}"
        )));
    }
    let (re, global) = compile_regex(pattern, flags)?;
    if global {
        return Err(Error::Unsupported(
            "regexp_substr() does not support the \"global\" option".to_owned(),
        ));
    }
    // `start` counts characters, not bytes; a start past the end of the string finds nothing.
    let start_char = usize::try_from(start - 1).unwrap_or(usize::MAX);
    let byte_off = if start_char == 0 {
        0
    } else {
        match source.char_indices().nth(start_char) {
            Some((b, _)) => b,
            None => return Ok(ast::Value::Null),
        }
    };
    let hay = source.get(byte_off..).unwrap_or("");
    // The N-th match from the start offset; `subexpr` picks the capture group (0 = whole match).
    let nth = usize::try_from(n - 1).unwrap_or(usize::MAX);
    let Some(caps) = re.captures_iter(hay).nth(nth) else {
        return Ok(ast::Value::Null);
    };
    let group = subexpr_group(subexpr, &re);
    Ok(caps.get(group).map_or(ast::Value::Null, |m| {
        ast::Value::Text(m.as_str().to_owned())
    }))
}

/// Map a `subexpr` argument (of `regexp_substr`/`regexp_instr`) to the capture-group index to read.
/// `0` is the whole match; a positive value selects that parenthesized group. As a special case, a
/// pattern with NO capture groups treats `subexpr = 1` as the whole match too (the reference engine
/// counts the entire pattern as subexpression 1 when there are no explicit groups). A value beyond
/// the group count maps to a non-existent index, which the caller resolves to "no match".
fn subexpr_group(subexpr: i64, re: &regex::Regex) -> usize {
    if subexpr == 1 && re.captures_len() == 1 {
        return 0;
    }
    usize::try_from(subexpr).unwrap_or(usize::MAX)
}

/// Split `source` on each match of `pattern` into owned pieces — the shared core of
/// `REGEXP_SPLIT_TO_ARRAY` and the set-returning `REGEXP_SPLIT_TO_TABLE`. A
/// non-matching pattern yields a single piece holding `source` unchanged.
pub(super) fn regexp_split_pieces(
    source: &str,
    pattern: &str,
    flags: &str,
) -> Result<Vec<String>, Error> {
    let (re, _global) = compile_regex(pattern, flags)?;
    Ok(re.split(source).map(str::to_owned).collect())
}

/// `REGEXP_SPLIT_TO_ARRAY(s, pattern [, flags])` — split `s` on each match of `pattern` into a
/// `TEXT[]`. A non-matching pattern yields a single-element array holding `s` unchanged.
fn regexp_split_to_array(source: &str, pattern: &str, flags: &str) -> Result<ast::Value, Error> {
    let parts = regexp_split_pieces(source, pattern, flags)?
        .into_iter()
        .map(ast::Value::Text)
        .collect();
    Ok(ast::Value::Array(parts))
}

/// `CONCAT(a, b, ...)` — concatenate the text of every non-`NULL` argument; `NULL`s contribute
/// nothing and the result is never `NULL` (`''` when all arguments are `NULL`).
/// `QUOTE_NULLABLE(x)` — like `quote_literal`, but a NULL argument returns the unquoted text `NULL`
/// so it can be spliced into dynamic SQL. A non-NULL value is rendered to text and single-quoted
/// (embedded quotes doubled), exactly as `quote_literal`.
/// `ARRAY_FILL(value, dims)` — a one-dimensional array of `value` repeated `dims[1]` times. NusaDB
/// arrays are one-dimensional, so `dims` must have exactly one element; a size below zero or above the
/// reference engine's cap is rejected, and a NULL `value` fills the slots with NULLs. NULL `dims`
/// yields NULL.
fn eval_array_fill(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    // The reference engine's maximum number of array elements.
    const MAX_ARRAY_LEN: i64 = 134_217_727;
    let [value_arg, dims_arg] = args else {
        return Err(Error::FunctionArgs(
            "array_fill() expects 2 arguments".to_owned(),
        ));
    };
    let value = eval(value_arg, row)?;
    let ast::Value::Array(dims) = eval(dims_arg, row)? else {
        return Ok(ast::Value::Null);
    };
    if dims.len() != 1 {
        return Err(Error::Unsupported(
            "array_fill(): only one-dimensional arrays are supported".to_owned(),
        ));
    }
    let n = match dims.first() {
        Some(ast::Value::Int(n)) => *n,
        Some(ast::Value::Null) => {
            return Err(Error::InvalidParameterValue(
                "array_fill(): dimension must not be NULL".to_owned(),
            ));
        },
        _ => {
            return Err(Error::InvalidStatement(
                "array_fill(): dimension must be an integer".to_owned(),
            ));
        },
    };
    if !(0..=MAX_ARRAY_LEN).contains(&n) {
        return Err(Error::LimitExceeded(format!(
            "array size exceeds the maximum allowed ({MAX_ARRAY_LEN})"
        )));
    }
    let count = usize::try_from(n).unwrap_or(0);
    Ok(ast::Value::Array(vec![value; count]))
}

fn eval_quote_nullable(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let [arg] = args else {
        return Err(Error::FunctionArgs(
            "quote_nullable() expects 1 argument".to_owned(),
        ));
    };
    Ok(match eval(arg, row)? {
        ast::Value::Null => ast::Value::Text("NULL".to_owned()),
        value => ast::Value::Text(quote_literal(&text_output(value)?)),
    })
}

fn eval_concat(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let mut out = String::new();
    for arg in args {
        match eval(arg, row)? {
            ast::Value::Null => {},
            value => {
                let text = text_output(value)?;
                within_value_limit(out.len().saturating_add(text.len()))?;
                out.push_str(&text);
            },
        }
    }
    Ok(ast::Value::Text(out))
}

/// The text OUTPUT of a value for `||`/`CONCAT` coercion — the reference
/// output function, not the cast: booleans render `t`/`f` (a CAST renders `true`/`false`),
/// everything else shares the cast-to-text rendering (one source of truth).
fn text_output(value: ast::Value) -> Result<String, Error> {
    match value {
        ast::Value::Text(s) => Ok(s),
        ast::Value::Bool(b) => Ok(if b { "t" } else { "f" }.to_owned()),
        other => match cast_value(other, ColumnType::Text)? {
            ast::Value::Text(s) => Ok(s),
            _ => Err(Error::Internal(
                "cast to TEXT did not yield text".to_owned(),
            )),
        },
    }
}

/// The text a `||` operand coerces to. Unlike [`text_output`] (used by `concat`/`concat_ws`, which
/// render a boolean via the type output function as `t`/`f`), the `||` operator coerces via the text
/// CAST, so a boolean renders `true`/`false` — matching the reference engine, where `'x' || true` is
/// `xtrue` while `concat('x', true)` is `xt`.
fn concat_operand_text(value: ast::Value) -> Result<String, Error> {
    match value {
        ast::Value::Text(s) => Ok(s),
        other => match cast_value(other, ColumnType::Text)? {
            ast::Value::Text(s) => Ok(s),
            _ => Err(Error::Internal(
                "cast to TEXT did not yield text".to_owned(),
            )),
        },
    }
}

/// `INT4RANGE(lo, hi [, bounds])` and its siblings — build a range from two bounds.
///
/// A `NULL` bound means unbounded on that side, so this does not propagate NULL the way a strict
/// function would. `bounds` selects the inclusivity (`'[)'` by default); it must be one of the four
/// bracket pairs and, unlike the bounds themselves, may not be `NULL` — there would be no default to
/// fall back to that the caller did not already get by omitting it.
fn eval_range_constructor(
    func: ast::ScalarFunc,
    args: &[TypedExpr],
    row: &Row,
) -> Result<ast::Value, Error> {
    let name = func.name();
    let kind = func
        .range_kind()
        .ok_or_else(|| Error::FunctionArgs(format!("{name}() is not a range constructor")))?;
    let [lo_expr, hi_expr, rest @ ..] = args else {
        return Err(Error::FunctionArgs(format!(
            "{name}() expects 2..=3 argument(s), got {}",
            args.len()
        )));
    };
    let bound = |e: &TypedExpr| -> Result<Option<ast::Value>, Error> {
        Ok(match eval(e, row)? {
            ast::Value::Null => None,
            v => Some(range_element(v, kind, name)?),
        })
    };
    let lower = bound(lo_expr)?;
    let upper = bound(hi_expr)?;
    let (lower_inc, upper_inc) = match rest.first() {
        None => (true, false), // the default `[)`
        Some(e) => match eval(e, row)? {
            ast::Value::Text(s) => match s.as_str() {
                "[)" => (true, false),
                "(]" => (false, true),
                "[]" => (true, true),
                "()" => (false, false),
                other => {
                    return Err(Error::Coded {
                        message: format!("invalid range bound flags for {name}(): {other}"),
                        sqlstate: "22P02",
                    });
                },
            },
            ast::Value::Null => {
                return Err(Error::Coded {
                    message: format!("{name}() bound flags must not be null"),
                    sqlstate: "22004",
                });
            },
            other => {
                return Err(Error::FunctionArgs(format!(
                    "{name}() bound flags must be text, got {other:?}"
                )));
            },
        },
    };
    let r =
        crate::range::RangeVal::new(kind, lower, upper, lower_inc, upper_inc).ok_or_else(|| {
            Error::Coded {
                message: format!(
                    "{name}() lower bound must be less than or equal to the upper bound"
                ),
                sqlstate: "22000",
            }
        })?;
    Ok(ast::Value::Range(Box::new(r)))
}

/// Convert an evaluated bound to the value variant `kind` encodes. The analyzer already restricted
/// the argument to the element type or a widening of it, so only that widening is applied here.
fn range_element(
    v: ast::Value,
    kind: nusadb_core::engine::RangeKind,
    name: &str,
) -> Result<ast::Value, Error> {
    use nusadb_core::engine::RangeKind;
    Ok(match (v, kind) {
        // An INT bound of a numeric range widens exactly, the way `compare` already treats it.
        (ast::Value::Int(i), RangeKind::Num) => {
            ast::Value::Numeric(crate::numeric::Decimal::from_i64(i))
        },
        (v @ ast::Value::Int(_), RangeKind::Int)
        | (v @ ast::Value::Numeric(_), RangeKind::Num)
        | (v @ ast::Value::Date(_), RangeKind::Date)
        | (v @ ast::Value::Timestamp(_), RangeKind::Ts)
        | (v @ ast::Value::TimestampTz(_), RangeKind::TsTz) => v,
        (other, _) => {
            return Err(Error::FunctionArgs(format!(
                "{name}() bound is not a {} element: {other:?}",
                kind.name()
            )));
        },
    })
}

/// `NUM_NONNULLS(...)` / `NUM_NULLS(...)` — count the arguments that are (`count_nulls`) or are not
/// (`!count_nulls`) `NULL`. The result is always a non-`NULL` `INT`.
fn eval_num_nulls(args: &[TypedExpr], row: &Row, count_nulls: bool) -> Result<ast::Value, Error> {
    let mut count: i64 = 0;
    for arg in args {
        if matches!(eval(arg, row)?, ast::Value::Null) == count_nulls {
            count += 1;
        }
    }
    Ok(ast::Value::Int(count))
}

/// `CONCAT_WS(sep, a, b, ...)` — join the non-`NULL` data arguments with `sep`. A `NULL` separator
/// yields `NULL`; `NULL` data arguments are skipped (and produce no extra separators).
fn eval_concat_ws(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let mut it = args.iter();
    let sep = match it.next() {
        Some(sep_expr) => match eval(sep_expr, row)? {
            ast::Value::Text(s) => s,
            // NULL (or, defensively, a non-text) separator → NULL.
            _ => return Ok(ast::Value::Null),
        },
        // No separator: the analyzer requires ≥1 argument, so this is unreachable.
        None => return Ok(ast::Value::Text(String::new())),
    };
    let mut parts = Vec::new();
    for arg in it {
        match eval(arg, row)? {
            ast::Value::Null => {},
            value => parts.push(text_output(value)?),
        }
    }
    Ok(ast::Value::Text(parts.join(&sep)))
}

/// `NULLIF(a, b)` — `NULL` when `a = b` is true, otherwise `a`. Equivalent to
/// `CASE WHEN a = b THEN NULL ELSE a END`, so a `NULL` operand (where `a = b` is unknown) returns `a`.
/// `nusadb_cancel_session(pid)`: ask the session `pid` to stop its statement, as the role the
/// statement acts as (see [`crate::sessions::cancel_statement`]). `NULL` for a `NULL` pid; `false`
/// with a `WARNING` when no session the caller may reach has the pid; the caller's own pid cancels
/// the caller's own statement (`57014`).
fn eval_cancel_session(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let [arg] = args else {
        return Err(Error::ArityMismatch {
            context: "function `nusadb_cancel_session`".to_owned(),
            expected: 1,
            found: args.len(),
        });
    };
    let pid = match eval(arg, row)? {
        ast::Value::Null => return Ok(ast::Value::Null),
        ast::Value::Int(pid) => pid,
        _ => {
            return Err(Error::FunctionArgs(
                "nusadb_cancel_session() takes a process id (BIGINT)".to_owned(),
            ));
        },
    };
    let caller = super::session_ctx::current_user();
    // A cancelled statement stays cancelled whatever happens to this one's transaction.
    crate::retry::note_lasting_effect();
    let outcome = with_exec_context(|engine, txn| {
        let session = crate::rbac::ResolvedSession::resolve(engine, txn, &caller)?;
        crate::sessions::cancel_statement(
            super::session_ctx::connection_pid(),
            pid,
            &session,
            |role| {
                crate::rbac::ResolvedSession::resolve(engine, txn, role)
                    .map(|role| role.is_superuser())
            },
        )
    })
    .ok_or_else(|| {
        Error::Unsupported("nusadb_cancel_session() cannot be called in this context".to_owned())
    })??;
    match outcome {
        crate::sessions::CancelOutcome::NotFound => {
            crate::notice::raise(
                crate::notice::Severity::Warning,
                "01000",
                format!("PID {pid} is not a NusaDB server process"),
            );
            Ok(ast::Value::Bool(false))
        },
        crate::sessions::CancelOutcome::Own => Err(Error::Cancelled),
        crate::sessions::CancelOutcome::Signalled => Ok(ast::Value::Bool(true)),
    }
}

/// `nusadb_terminate_session(pid)`: end the session `pid`, as the role the statement acts as, under
/// the rule of `nusadb_cancel_session` (see [`crate::sessions::terminate_session`]). `NULL` for a
/// `NULL` pid; `false` with a `WARNING` when no session the caller may reach has the pid; `true`
/// once the session is told to end, the caller's own included. Another session ends at its next
/// check point, or at once when it waits for its client, with `57P01`, and its open transaction
/// rolls back; the caller's own session ends that way after this statement returns.
fn eval_terminate_session(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let [arg] = args else {
        return Err(Error::ArityMismatch {
            context: "function `nusadb_terminate_session`".to_owned(),
            expected: 1,
            found: args.len(),
        });
    };
    let pid = match eval(arg, row)? {
        ast::Value::Null => return Ok(ast::Value::Null),
        ast::Value::Int(pid) => pid,
        _ => {
            return Err(Error::FunctionArgs(
                "nusadb_terminate_session() takes a process id (BIGINT)".to_owned(),
            ));
        },
    };
    let caller = super::session_ctx::current_user();
    // An ended session stays ended whatever happens to this statement's transaction.
    crate::retry::note_lasting_effect();
    let found = with_exec_context(|engine, txn| {
        let session = crate::rbac::ResolvedSession::resolve(engine, txn, &caller)?;
        crate::sessions::terminate_session(
            super::session_ctx::connection_pid(),
            pid,
            &session,
            |role| {
                crate::rbac::ResolvedSession::resolve(engine, txn, role)
                    .map(|role| role.is_superuser())
            },
        )
    })
    .ok_or_else(|| {
        Error::Unsupported("nusadb_terminate_session() cannot be called in this context".to_owned())
    })??;
    if !found {
        crate::notice::raise(
            crate::notice::Severity::Warning,
            "01000",
            format!("PID {pid} is not a NusaDB server process"),
        );
    }
    Ok(ast::Value::Bool(found))
}

fn eval_nullif(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let (Some(a_expr), Some(b_expr)) = (args.first(), args.get(1)) else {
        return Ok(ast::Value::Null);
    };
    let a = eval(a_expr, row)?;
    let b = eval(b_expr, row)?;
    if !matches!(a, ast::Value::Null)
        && !matches!(b, ast::Value::Null)
        && compare(&a, &b) == Ordering::Equal
    {
        return Ok(ast::Value::Null);
    }
    Ok(a)
}

/// `GREATEST`/`LEAST` — the largest (`greatest = true`) or smallest non-`NULL` argument, or `NULL`
/// when every argument is `NULL` (SQL skips `NULL`s rather than propagating).
fn eval_greatest_least(args: &[TypedExpr], row: &Row, greatest: bool) -> Result<ast::Value, Error> {
    let mut best: Option<ast::Value> = None;
    for arg in args {
        let v = eval(arg, row)?;
        if matches!(v, ast::Value::Null) {
            continue;
        }
        best = Some(match best {
            None => v,
            Some(cur) => {
                let pick_new = if greatest {
                    compare(&v, &cur) == Ordering::Greater
                } else {
                    compare(&v, &cur) == Ordering::Less
                };
                if pick_new { v } else { cur }
            },
        });
    }
    Ok(best.unwrap_or(ast::Value::Null))
}

/// `JSONB_SET(target, path, new_value, create_missing)`: set the value at `path` in the JSON
/// `target`. The target arrives as `Json` (or coerced `Text`); the path is a `TEXT[]` of object keys /
/// array indices; the new value is `Json`/`Text` and embeds as JSON.
fn json_set(
    target: &ast::Value,
    path: &[ast::Value],
    new: &ast::Value,
    create_missing: bool,
) -> ast::Value {
    let (ast::Value::Json(target) | ast::Value::JsonText(target) | ast::Value::Text(target)) =
        target
    else {
        return ast::Value::Null;
    };
    let keys: Vec<String> = path
        .iter()
        .map(|p| match p {
            ast::Value::Text(s) => s.clone(),
            other => crate::display::value_text(other),
        })
        .collect();
    let new_json = crate::json::value_to_json(new);
    crate::json::set_path(target, &keys, new_json, create_missing)
        .map_or(ast::Value::Null, ast::Value::Json)
}

/// `JSONB_SET_LAX(target, path, new_value [, create_missing [, null_value_treatment]])`.
///
/// With a non-NULL `new_value` this is exactly `jsonb_set`. With a SQL-NULL `new_value` the
/// `null_value_treatment` chooses the outcome: `use_json_null` (the default) stores a JSON null,
/// `delete_key` removes the element at the path, `return_target` yields the target unchanged, and
/// `raise_exception` is a loud error; any other treatment string is a loud error. A NULL target,
/// path, or create-missing flag yields NULL.
fn eval_jsonb_set_lax(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    use ast::Value;
    let (Some(target_expr), Some(path_expr), Some(new_expr)) =
        (args.first(), args.get(1), args.get(2))
    else {
        return Err(Error::FunctionArgs(
            "jsonb_set_lax() expects 3 to 5 arguments".to_owned(),
        ));
    };
    let target = eval(target_expr, row)?;
    let target = as_jsonb(&target)?.into_owned();
    let path = eval(path_expr, row)?;
    let new = eval(new_expr, row)?;
    let create = match args.get(3) {
        Some(e) => eval(e, row)?,
        None => Value::Bool(true),
    };
    // A NULL target / path / create-missing flag propagates NULL.
    let (Value::Json(_) | Value::JsonText(_) | Value::Text(_)) = target else {
        return Ok(Value::Null);
    };
    let Value::Array(path_items) = &path else {
        return Ok(Value::Null);
    };
    let Value::Bool(create_missing) = create else {
        return Ok(Value::Null);
    };
    // The document is read whole into a tree, and the value placed in it too.
    let _trees = hold_tree(document_tree(Some(&target)).and(crate::json::value_tree_size(&new)))?;
    // A non-NULL new_value behaves exactly like jsonb_set.
    if !matches!(new, Value::Null) {
        return Ok(json_set(&target, path_items, &new, create_missing));
    }
    // new_value is NULL — the treatment decides the outcome.
    let treatment = match args.get(4) {
        Some(e) => eval(e, row)?,
        None => Value::Text("use_json_null".to_owned()),
    };
    let Value::Text(mode) = &treatment else {
        return Ok(Value::Null);
    };
    match mode.as_str() {
        "use_json_null" => Ok(json_set(&target, path_items, &Value::Null, create_missing)),
        "delete_key" => json_delete_path_op(&target, &path),
        "return_target" => {
            let (Value::Json(s) | Value::JsonText(s) | Value::Text(s)) = &target else {
                return Ok(Value::Null);
            };
            Ok(crate::json::canonicalize(s).map_or(Value::Null, Value::Json))
        },
        "raise_exception" => Err(Error::Coded {
            message: "JSON value must not be null".to_owned(),
            sqlstate: "22004", // null_value_not_allowed
        }),
        other => Err(Error::Coded {
            message: format!(
                "null_value_treatment must be \"delete_key\", \"return_target\", \
                 \"use_json_null\", or \"raise_exception\", got \"{other}\""
            ),
            sqlstate: "22023",
        }),
    }
}

/// `XMLCONCAT(xml, ...)` — concatenate the argument `xml` values' text. NULL arguments are skipped
/// (not propagated); the result is NULL only when every argument is NULL.
fn eval_xmlconcat(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let mut out = String::new();
    let mut any = false;
    for arg in args {
        match eval(arg, row)? {
            ast::Value::Xml(s) | ast::Value::Text(s) => {
                out.push_str(&s);
                any = true;
            },
            // A NULL argument is skipped (the analyzer admits only XML or a bare NULL, so any other
            // value here is treated as a safe skip too).
            _ => {},
        }
    }
    Ok(if any {
        ast::Value::Xml(out)
    } else {
        ast::Value::Null
    })
}

/// `JSONB_INSERT(target, path, new_value [, insert_after])` — insert `new_value` at `path` without
/// overwriting. Mirrors [`json_set`] but never replaces an existing value.
fn json_insert(
    target: &ast::Value,
    path: &[ast::Value],
    new: &ast::Value,
    insert_after: bool,
) -> ast::Value {
    let (ast::Value::Json(target) | ast::Value::JsonText(target) | ast::Value::Text(target)) =
        target
    else {
        return ast::Value::Null;
    };
    let keys: Vec<String> = path
        .iter()
        .map(|p| match p {
            ast::Value::Text(s) => s.clone(),
            other => crate::display::value_text(other),
        })
        .collect();
    let new_json = crate::json::value_to_json(new);
    crate::json::insert_path(target, &keys, new_json, insert_after)
        .map_or(ast::Value::Null, ast::Value::Json)
}

/// `ARRAY_APPEND(arr, elem)` / `ARRAY_PREPEND(elem, arr)` / `ARRAY_CAT(a, b)`. A `NULL` array
/// operand is treated as an empty array; a `NULL` element is stored as a `NULL` element. A non-array,
/// non-NULL array operand is impossible after analysis and falls back to `NULL`.
fn eval_array_mutate(
    func: ast::ScalarFunc,
    args: &[TypedExpr],
    row: &Row,
) -> Result<ast::Value, Error> {
    use ast::ScalarFunc as F;
    let [a_expr, b_expr] = args else {
        return Ok(ast::Value::Null);
    };
    let a = operand(a_expr, row)?;
    let b = operand(b_expr, row)?;
    // The standard does not define element append / search over multiple dimensions — raise rather
    // than guess. Reject a multidimensional operand loudly instead of returning a silently wrong result.
    for value in [&*a, &*b] {
        if let ast::Value::Array(items) = value
            && array_is_multidim(items)
        {
            return Err(Error::Unsupported(
                "array append/search is not supported on multidimensional arrays".to_owned(),
            ));
        }
    }
    if func == F::ArrayCat {
        within_value_limit(concat_operand_len(&a).saturating_add(concat_operand_len(&b)))?;
        // Made once at its size from the operands read in place; a NULL operand adds nothing, and
        // two NULL operands give NULL.
        if matches!(*a, ast::Value::Null) && matches!(*b, ast::Value::Null) {
            return Ok(ast::Value::Null);
        }
        let items = |v: &ast::Value| match v {
            ast::Value::Array(items) => Some(items.len()),
            ast::Value::Null => Some(0),
            _ => None,
        };
        return Ok(match (items(&a), items(&b)) {
            (Some(left), Some(right)) => {
                let mut out = Vec::with_capacity(left.saturating_add(right));
                for value in [&*a, &*b] {
                    if let ast::Value::Array(items) = value {
                        out.extend(items.iter().cloned());
                    }
                }
                ast::Value::Array(out)
            },
            _ => ast::Value::Null,
        });
    }
    let (a, b) = (a.into_owned(), b.into_owned());
    // Decode an array operand into its element vector; a NULL array is an empty vector.
    let as_items = |v: ast::Value| match v {
        ast::Value::Array(items) => Some(items),
        ast::Value::Null => Some(Vec::new()),
        _ => None,
    };
    Ok(match func {
        F::ArrayAppend => as_items(a).map_or(ast::Value::Null, |mut items| {
            items.push(b);
            ast::Value::Array(items)
        }),
        F::ArrayPrepend => as_items(b).map_or(ast::Value::Null, |mut items| {
            items.insert(0, a);
            ast::Value::Array(items)
        }),
        // ARRAY_POSITION: 1-based index of the first element equal to `b`, or NULL.
        F::ArrayPosition => match a {
            ast::Value::Array(items) => items
                .iter()
                .position(|it| value_eq(it, &b))
                .map_or(ast::Value::Null, |i| {
                    ast::Value::Int(i64::try_from(i + 1).unwrap_or(i64::MAX))
                }),
            _ => ast::Value::Null,
        },
        // ARRAY_POSITIONS: an INT[] of every 1-based index where an element equals `b` (NULL `b`
        // finds NULL elements); an empty array if none, NULL if the array operand is NULL.
        F::ArrayPositions => match a {
            ast::Value::Array(items) => ast::Value::Array(
                items
                    .iter()
                    .enumerate()
                    .filter(|(_, it)| value_eq(it, &b))
                    .map(|(i, _)| ast::Value::Int(i64::try_from(i + 1).unwrap_or(i64::MAX)))
                    .collect(),
            ),
            _ => ast::Value::Null,
        },
        // ARRAY_REMOVE: drop every element equal to `b` (NULL `b` removes the NULL elements).
        F::ArrayRemove => match a {
            ast::Value::Array(items) => {
                ast::Value::Array(items.into_iter().filter(|it| !value_eq(it, &b)).collect())
            },
            _ => ast::Value::Null,
        },
        _ => ast::Value::Null,
    })
}

/// `ARRAY_REPLACE(arr, from, to)`: `arr` with every element equal to `from` replaced by `to`.
/// A NULL `from` matches the array's NULL elements; a NULL array operand yields NULL.
fn eval_array_replace(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let [arr_expr, from_expr, to_expr] = args else {
        return Ok(ast::Value::Null);
    };
    let arr = eval(arr_expr, row)?;
    let from = eval(from_expr, row)?;
    let to = eval(to_expr, row)?;
    if let ast::Value::Array(items) = &arr
        && array_is_multidim(items)
    {
        return Err(Error::Unsupported(
            "ARRAY_REPLACE is not supported on multidimensional arrays".to_owned(),
        ));
    }
    Ok(match arr {
        ast::Value::Array(items) => ast::Value::Array(
            items
                .into_iter()
                .map(|it| if value_eq(&it, &from) { to.clone() } else { it })
                .collect(),
        ),
        _ => ast::Value::Null,
    })
}

/// Element equality for the array-search functions: two `NULL`s are equal (so `ARRAY_POSITION`/
/// `ARRAY_REMOVE` can find/remove `NULL` elements), a `NULL` matches nothing else, otherwise the
/// values are compared by the standard ordering.
fn value_eq(a: &ast::Value, b: &ast::Value) -> bool {
    match (a, b) {
        (ast::Value::Null, ast::Value::Null) => true,
        (ast::Value::Null, _) | (_, ast::Value::Null) => false,
        (x, y) => compare(x, y) == Ordering::Equal,
    }
}

/// `FORMAT(fmt, ...)`: substitute the trailing arguments into the format string's specifiers.
///
/// Supported specifiers: `%s` (the argument as plain text; a NULL renders as the empty string), `%I`
/// (as a SQL identifier, like `QUOTE_IDENT`; a NULL is an error), `%L` (as a SQL literal, like
/// `QUOTE_LITERAL`; a NULL renders as the unquoted word `NULL`), and `%%` (a literal `%`). Arguments
/// are consumed left to right; a specifier with no remaining argument, or an unknown specifier, is an
/// error. A NULL format string yields NULL.
fn eval_format(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let Some((fmt_expr, rest)) = args.split_first() else {
        return Err(Error::FunctionArgs(
            "format() expects at least 1 argument".to_owned(),
        ));
    };
    let fmt = match eval(fmt_expr, row)? {
        ast::Value::Null => return Ok(ast::Value::Null),
        ast::Value::Text(s) => s,
        other => crate::display::value_text(&other),
    };
    // Pre-evaluate the substitution arguments once, consumed in order by the specifiers.
    let mut values = Vec::with_capacity(rest.len());
    for arg in rest {
        values.push(eval(arg, row)?);
    }
    let mut out = String::with_capacity(fmt.len());
    let mut next_arg = values.into_iter();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('%') => out.push('%'),
            Some(spec @ ('s' | 'I' | 'L')) => {
                let value = next_arg.next().ok_or_else(|| {
                    Error::InvalidParameterValue(format!("format(): too few arguments for %{spec}"))
                })?;
                match (spec, &value) {
                    ('s', ast::Value::Null) => {},
                    ('s', v) => out.push_str(&crate::display::value_text(v)),
                    ('I', ast::Value::Null) => {
                        return Err(Error::InvalidParameterValue(
                            "format(): NULL is not allowed for the %I specifier".to_owned(),
                        ));
                    },
                    ('I', v) => out.push_str(&quote_ident(&crate::display::value_text(v))),
                    ('L', ast::Value::Null) => out.push_str("NULL"),
                    ('L', v) => out.push_str(&quote_literal(&crate::display::value_text(v))),
                    _ => unreachable!("specifier guarded to s/I/L above"),
                }
            },
            Some(other) => {
                return Err(Error::InvalidParameterValue(format!(
                    "format(): unrecognized format specifier %{other}"
                )));
            },
            None => {
                return Err(Error::InvalidParameterValue(
                    "format(): dangling % at end of format string".to_owned(),
                ));
            },
        }
    }
    Ok(ast::Value::Text(out))
}

/// `TO_JSON(value)` / `TO_JSONB(value)`: serialize the argument to canonical JSON text. A NULL
/// argument becomes JSON `null`.
fn eval_to_json(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let [arg] = args else {
        return Err(Error::FunctionArgs(
            "to_json() expects 1 argument".to_owned(),
        ));
    };
    let value = eval(arg, row)?;
    let mut json = String::new();
    append_json(&value, &mut json)?;
    Ok(ast::Value::Json(json))
}

/// The `json` text of a value a `json` function reads: a `json` value's text, a `jsonb` value's
/// display text (what casting it to `json` gives), or a text as it is.
pub(super) fn json_text_of(value: &ast::Value) -> Cow<'_, str> {
    match value {
        ast::Value::JsonText(text) | ast::Value::Text(text) => Cow::Borrowed(text),
        ast::Value::Json(canonical) => Cow::Owned(crate::json::display_form(canonical)),
        other => Cow::Owned(crate::display::value_text(other)),
    }
}

/// `->`, `->>`, `#>` and `#>>` on a `json` value: read the text, give a member or element as
/// written (`->>` / `#>>`: a string's contents, SQL `NULL` for a JSON `null`), and of a key
/// written twice the last one.
fn json_text_op(op: ast::BinaryOp, doc: &str, right: &ast::Value) -> Result<ast::Value, Error> {
    use ast::BinaryOp as Op;
    let found = match (op, right) {
        (Op::JsonGet | Op::JsonGetText, ast::Value::Text(key)) => {
            crate::json_text::member(doc, key)
        },
        (Op::JsonGet | Op::JsonGetText, ast::Value::Int(index)) => {
            crate::json_text::element(doc, *index)
        },
        (Op::JsonGetPath | Op::JsonGetPathText, ast::Value::Array(items)) => {
            let Some(path) = items
                .iter()
                .map(|item| match item {
                    ast::Value::Text(step) => Some(step.as_str()),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
            else {
                return Ok(ast::Value::Null);
            };
            crate::json_text::at_path(doc, &path)
        },
        (Op::JsonGetPath | Op::JsonGetPathText, ast::Value::Text(path)) => {
            let Some(items) = crate::executor::row::parse_array_text(path) else {
                return Ok(ast::Value::Null);
            };
            return json_text_op(op, doc, &ast::Value::Array(items));
        },
        _ => None,
    };
    let Some(found) = found else {
        return Ok(ast::Value::Null);
    };
    Ok(match op {
        Op::JsonGet | Op::JsonGetPath => ast::Value::JsonText(found.to_owned()),
        _ => crate::json_text::scalar_text(found)?.map_or(ast::Value::Null, ast::Value::Text),
    })
}

/// Append `value` to `out` as an element of a `json` document the way the `json` builders write
/// it: a `json` value's text as it is, a `jsonb` value's display text, an array as `[a,b]`, and
/// any other value as [`append_json`] writes it.
pub(super) fn append_json_kept(value: &ast::Value, out: &mut String) -> Result<(), Error> {
    match value {
        ast::Value::JsonText(text) => out.push_str(text),
        ast::Value::Json(canonical) => out.push_str(&crate::json::display_form(canonical)),
        ast::Value::Null => out.push_str("null"),
        ast::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                append_json_kept(item, out)?;
            }
            out.push(']');
        },
        other => append_json(other, out)?,
    }
    Ok(())
}

/// `TO_JSON(value)`: the argument as `json` text (see [`append_json_kept`]).
fn eval_to_json_text(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let [arg] = args else {
        return Err(Error::FunctionArgs(
            "to_json() expects 1 argument".to_owned(),
        ));
    };
    let value = eval(arg, row)?;
    within_value_limit(json_text_bound(&value))?;
    let mut json = String::new();
    append_json_kept(&value, &mut json)?;
    Ok(ast::Value::JsonText(json))
}

/// `JSON_BUILD_OBJECT(k1, v1, ...)`: a `json` object with the members in argument order, a key
/// given twice kept twice, written `{"k" : v, ...}`.
fn eval_json_build_object_text(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let mut out = String::from("{");
    let mut bound = 2usize;
    for (i, pair) in args.chunks_exact(2).enumerate() {
        let [key_expr, val_expr] = pair else {
            continue;
        };
        let key = match eval(key_expr, row)? {
            ast::Value::Null => {
                return Err(Error::InvalidParameterValue(
                    "json_build_object(): object key must not be NULL".to_owned(),
                ));
            },
            other => crate::display::value_text(&other),
        };
        let value = eval(val_expr, row)?;
        bound = bound
            .saturating_add(json_string_len(&key))
            .saturating_add(json_text_bound(&value))
            .saturating_add(5);
        within_value_limit(bound)?;
        if i > 0 {
            out.push_str(", ");
        }
        crate::json::append_string(&key, &mut out);
        out.push_str(" : ");
        append_json_kept(&value, &mut out)?;
    }
    out.push('}');
    Ok(ast::Value::JsonText(out))
}

/// `JSON_BUILD_ARRAY(v1, v2, ...)`: a `json` array of the arguments in order, written `[a, b]`.
fn eval_json_build_array_text(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let mut out = String::from("[");
    let mut bound = 2usize;
    for (i, arg) in args.iter().enumerate() {
        let value = eval(arg, row)?;
        bound = bound
            .saturating_add(json_text_bound(&value))
            .saturating_add(2);
        within_value_limit(bound)?;
        if i > 0 {
            out.push_str(", ");
        }
        append_json_kept(&value, &mut out)?;
    }
    out.push(']');
    Ok(ast::Value::JsonText(out))
}

/// `JSON_OBJECT(...)`: a `json` object of text keys and values in order, written
/// `{"k" : "v", ...}`; a NULL value is `null` and a NULL key an error.
fn json_object_text_from(keys: &[&ast::Value], vals: &[&ast::Value]) -> Result<ast::Value, Error> {
    let mut out = String::from("{");
    for (i, (key, value)) in keys.iter().zip(vals).enumerate() {
        if matches!(key, ast::Value::Null) {
            return Err(Error::InvalidParameterValue(
                "null value not allowed for object key".to_owned(),
            ));
        }
        if i > 0 {
            out.push_str(", ");
        }
        crate::json::append_string(&text_output((*key).clone())?, &mut out);
        out.push_str(" : ");
        match value {
            ast::Value::Null => out.push_str("null"),
            other => crate::json::append_string(&text_output((*other).clone())?, &mut out),
        }
    }
    out.push('}');
    within_value_limit(out.len())?;
    Ok(ast::Value::JsonText(out))
}

/// `ROW_TO_JSON(...)`: serialize a row to a JSON object. The analyzer lowers both forms —
/// `row_to_json(row(a, b))` (positional field names `f1`, `f2`, …) and `row_to_json(t)` (a table /
/// alias, keyed by real column names) — to the same interleaved `key, value, key, value, …`
/// argument list, so this builds the object uniformly. A NULL value becomes JSON `null` (it does not
/// propagate NULL).
///
/// The object text is assembled in argument order by hand: `serde_json::Map` (the JSON builder's
/// backing store) sorts keys, which would both mis-order `f10` before `f2` and lose a table's column
/// order, so the declared field order is preserved explicitly here.
fn eval_row_to_json(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    use std::fmt::Write as _;
    let mut out = String::from("{");
    for (i, pair) in args.chunks_exact(2).enumerate() {
        let [key_expr, val_expr] = pair else { continue };
        let key = match eval(key_expr, row)? {
            ast::Value::Null => {
                return Err(Error::InvalidParameterValue(
                    "row_to_json(): field name must not be NULL".to_owned(),
                ));
            },
            other => crate::display::value_text(&other),
        };
        let value = eval(val_expr, row)?;
        let sep = if i == 0 { "" } else { "," };
        // Writing to a String is infallible.
        let _ = write!(out, "{sep}{}:", crate::json::string_literal(&key));
        append_json_kept(&value, &mut out)?;
    }
    out.push('}');
    Ok(ast::Value::JsonText(out))
}

/// Report a failed `jsonb_path_*` call against the argument that actually caused it.
///
/// The two failures arrive at the same call site but belong to different arguments, and the older
/// wording ("unsupported or invalid jsonpath") named the path even when the *document* was the
/// malformed one. They also want different classes — see each arm for which and why. Neither is
/// `feature_not_supported`, which would invite a caller to skip the statement over what is usually
/// a typo.
pub(super) fn jsonpath_error(
    func: &str,
    why: crate::json::PathQueryError,
    doc: &str,
    path: &str,
) -> Error {
    match why {
        // Not reachable from SQL: analysis requires argument 1 to be JSON-typed (a TEXT column is
        // refused with `42804`) and a literal is validated on the way in (`22P02`), so by here the
        // document has already parsed once. If it does not parse now, the engine stored or produced
        // something its own type system says is impossible — which is what `internal_error` is for,
        // and is not the caller's to fix.
        crate::json::PathQueryError::MalformedDocument => Error::Internal(format!(
            "{func}: a value typed JSON did not parse: {}",
            truncate_for_message(doc)
        )),
        crate::json::PathQueryError::UnusablePath => Error::InvalidParameterValue(format!(
            "{func}: `{path}` is not a jsonpath this server accepts (supported: `$` root, `.key`, \
             `.*`, `['key']`, `[n]`, `[*]`)"
        )),
        // A filter nested past what the engine walks: refused up front, like a statement nested
        // too deep, rather than evaluated.
        crate::json::PathQueryError::TooDeep(limit) => Error::ValueNestingTooDeep {
            what: "jsonpath",
            limit,
        },
        crate::json::PathQueryError::OutOfStack => Error::StackDepthExceeded {
            stack_kib: crate::stack::statement_stack_size() / 1024,
        },
    }
}

/// Keep an offending value short enough to read in an error message.
fn truncate_for_message(value: &str) -> String {
    const MAX: usize = 60;
    match value.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &value[..cut]),
        None => value.to_owned(),
    }
}

/// `JSON_BUILD_OBJECT(k1, v1, ...)`: build a JSON object from alternating key/value arguments.
/// Keys are coerced to text and must not be NULL; values serialize to JSON (a NULL value → `null`).
/// `JSON_OBJECT(pairs)` — a JSON object from a flat text array of alternating key/value elements
/// (must be even length). Keys render to text (a NULL key errors); values become JSON strings, a NULL
/// value becoming JSON `null` (the array is `text[]`, so `value_to_json` yields a string per value).
fn json_object_from_pairs(items: &[ast::Value]) -> Result<ast::Value, Error> {
    if !items.len().is_multiple_of(2) {
        return Err(Error::InvalidParameterValue(
            "array must have even number of elements".to_owned(),
        ));
    }
    let mut pairs = Vec::with_capacity(items.len() / 2);
    for chunk in items.chunks_exact(2) {
        let [key, value] = chunk else { continue };
        if matches!(key, ast::Value::Null) {
            return Err(Error::InvalidParameterValue(
                "null value not allowed for object key".to_owned(),
            ));
        }
        pairs.push((text_output(key.clone())?, value));
    }
    Ok(ast::Value::Json(json_object_text(pairs)?))
}

/// `JSON_OBJECT(keys, values)` — a JSON object from parallel key/value text arrays (equal length).
fn json_object_from_kv(keys: &[ast::Value], vals: &[ast::Value]) -> Result<ast::Value, Error> {
    if keys.len() != vals.len() {
        return Err(Error::InvalidParameterValue(
            "mismatched array dimensions".to_owned(),
        ));
    }
    let mut pairs = Vec::with_capacity(keys.len());
    for (key, value) in keys.iter().zip(vals) {
        if matches!(key, ast::Value::Null) {
            return Err(Error::InvalidParameterValue(
                "null value not allowed for object key".to_owned(),
            ));
        }
        pairs.push((text_output(key.clone())?, value));
    }
    Ok(ast::Value::Json(json_object_text(pairs)?))
}

fn eval_json_build_object(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let mut keys = Vec::with_capacity(args.len() / 2);
    let mut vals = Vec::with_capacity(args.len() / 2);
    // The document is checked against the size limit of one value before it is made.
    let mut bound = 2usize;
    for pair in args.chunks_exact(2) {
        let [key_expr, val_expr] = pair else {
            continue;
        };
        let key = match eval(key_expr, row)? {
            ast::Value::Null => {
                return Err(Error::InvalidParameterValue(
                    "json_build_object(): object key must not be NULL".to_owned(),
                ));
            },
            other => crate::display::value_text(&other),
        };
        let val = eval(val_expr, row)?;
        bound = bound
            .saturating_add(json_string_len(&key))
            .saturating_add(json_text_bound(&val));
        within_value_limit(bound)?;
        keys.push(key);
        vals.push(val);
    }
    Ok(ast::Value::Json(json_object_text(
        keys.into_iter().zip(&vals).collect(),
    )?))
}

/// At most how many bytes `value` takes as an element of a JSON document being built: text becomes
/// a JSON string, counted with its escapes; a document it cannot read as JSON becomes one too, and
/// its escaping can double it.
fn json_text_bound(value: &ast::Value) -> usize {
    match value {
        ast::Value::Text(s) => json_string_len(s),
        ast::Value::Json(s) | ast::Value::JsonText(s) => {
            s.len().saturating_mul(2).saturating_add(4)
        },
        other => 64 + super::ops::value_heap_bytes_of(other).saturating_mul(2),
    }
}

/// The bytes of `s` as a JSON string: its two quotes, and each character that is escaped counted
/// with its escape.
fn json_string_len(s: &str) -> usize {
    s.bytes().fold(2usize, |len, byte| {
        len.saturating_add(match byte {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => 2,
            0..=0x1f => 6,
            _ => 1,
        })
    })
}

/// `json_build_array(v1, v2, ...)`: build a JSON array from the arguments in order. A NULL
/// argument becomes JSON `null` (it does not propagate NULL), so this skips the NULL-strict path.
fn eval_json_build_array(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let mut items = Vec::with_capacity(args.len());
    // The document is checked against the size limit of one value before it is made.
    let mut bound = 2usize;
    for arg in args {
        let value = eval(arg, row)?;
        bound = bound.saturating_add(json_text_bound(&value));
        within_value_limit(bound)?;
        items.push(value);
    }
    Ok(ast::Value::Json(json_array_text(&items)?))
}

/// `LEFT(s, n)` — first `n` characters; a negative `n` drops the last `|n|` characters.
fn left(s: &str, n: i64) -> String {
    let len = char_len(s);
    let take = if n < 0 { (len + n).max(0) } else { n.min(len) };
    s.chars().take(usize::try_from(take).unwrap_or(0)).collect()
}

/// `RIGHT(s, n)` — last `n` characters; a negative `n` drops the first `|n|` characters.
fn right(s: &str, n: i64) -> String {
    let len = char_len(s);
    let skip = if n < 0 {
        n.saturating_neg().min(len)
    } else {
        (len - n).max(0)
    };
    s.chars().skip(usize::try_from(skip).unwrap_or(0)).collect()
}

/// `SPLIT_PART(s, delim, n)` — the `n`th field of `s` split on `delim`. A positive `n` counts from
/// the start (1-based); a negative `n` counts from the end (`-1` is the last field), matching the
/// reference engine. `n = 0` is an error ("field position must not be zero"). An out-of-range field
/// yields `''`. An empty `delim` treats `s` as a single field.
fn split_part(s: &str, delim: &str, n: i64) -> Result<String, Error> {
    if n == 0 {
        return Err(Error::InvalidParameterValue(
            "field position must not be zero".to_owned(),
        ));
    }
    let fields: Vec<&str> = if delim.is_empty() {
        vec![s]
    } else {
        s.split(delim).collect()
    };
    let len = i64::try_from(fields.len()).unwrap_or(i64::MAX);
    // A negative `n` indexes from the end: `-1` → the last field.
    let idx = if n < 0 { len + n } else { n - 1 };
    if idx < 0 || idx >= len {
        return Ok(String::new());
    }
    Ok(fields
        .get(usize::try_from(idx).unwrap_or(usize::MAX))
        .copied()
        .unwrap_or("")
        .to_owned())
}

/// `REVERSE(s)` — the characters of `s` in reverse order.
fn reverse(s: &str) -> String {
    s.chars().rev().collect()
}

/// `OVERLAY(s PLACING r FROM start [FOR len])` — replace `len` characters of `s` (default: the
/// character length of `r`) starting at 1-based `start` with `r`. Operates on Unicode scalar
/// values, not bytes. Out-of-range `start`/`len` are clamped to the string, so the result is always
/// well-defined and never panics.
fn overlay(s: &str, replacement: &str, start: i64, for_len: Option<i64>) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    // 1-based `start` → 0-based, clamped to `[0, n]`.
    let start0 = if start <= 1 {
        0
    } else {
        usize::try_from(start - 1).unwrap_or(usize::MAX).min(n)
    };
    // The number of characters to remove: the explicit FOR length (a negative value removes none),
    // else the character length of the replacement (the SQL-standard default).
    let remove = for_len.map_or_else(
        || replacement.chars().count(),
        |len| usize::try_from(len).unwrap_or(0),
    );
    let end0 = start0.saturating_add(remove).min(n);
    let mut out = String::with_capacity(s.len() + replacement.len());
    // Both slices are clamped to `[0, n]`, so `get` always succeeds; `unwrap_or` is a belt-and-braces
    // guard that keeps the function panic-free.
    out.extend(chars.get(..start0).unwrap_or(&[]).iter());
    out.push_str(replacement);
    out.extend(chars.get(end0..).unwrap_or(&[]).iter());
    out
}

/// `QUOTE_LITERAL(s)` — wrap `s` as a single-quoted SQL string literal, doubling any embedded single
/// quote so the result re-parses to the original text.
fn quote_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push('\'');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Reserved keywords that must be quoted by [`quote_ident`] even though they match the safe
/// identifier pattern. This mirrors the reference engine's `quote_ident`, which quotes any keyword
/// whose category is not "unreserved" (so `select`/`from`/`table`/`user`/`check`… are quoted, while
/// unreserved words like `name`/`value`/`type` are not). Sorted for binary search (asserted by a
/// unit test); every entry is lowercase, so a lookup is only meaningful for an all-lowercase input.
const RESERVED_KEYWORDS: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "between",
    "bigint",
    "binary",
    "bit",
    "boolean",
    "both",
    "case",
    "cast",
    "char",
    "character",
    "check",
    "coalesce",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "dec",
    "decimal",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "exists",
    "extract",
    "false",
    "fetch",
    "float",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "greatest",
    "group",
    "grouping",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "inout",
    "int",
    "integer",
    "intersect",
    "interval",
    "into",
    "is",
    "isnull",
    "join",
    "json_array",
    "json_arrayagg",
    "json_object",
    "json_objectagg",
    "lateral",
    "leading",
    "least",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "national",
    "natural",
    "nchar",
    "none",
    "normalize",
    "not",
    "notnull",
    "null",
    "nullif",
    "numeric",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "out",
    "outer",
    "overlaps",
    "overlay",
    "placing",
    "position",
    "precision",
    "primary",
    "real",
    "references",
    "returning",
    "right",
    "row",
    "select",
    "session_user",
    "setof",
    "similar",
    "smallint",
    "some",
    "substring",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "time",
    "timestamp",
    "to",
    "trailing",
    "treat",
    "trim",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "values",
    "varchar",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
    "xmlattributes",
    "xmlconcat",
    "xmlelement",
    "xmlexists",
    "xmlforest",
    "xmlnamespaces",
    "xmlparse",
    "xmlpi",
    "xmlroot",
    "xmlserialize",
    "xmltable",
];

/// `QUOTE_IDENT(s)` — quote `s` for use as a SQL identifier. A string that is already a safe unquoted
/// identifier (`[a-z_][a-z0-9_]*`) and is not a reserved keyword is returned unchanged; otherwise it
/// is wrapped in double quotes with any embedded double quote doubled.
fn quote_ident(s: &str) -> String {
    let matches_pattern = {
        let mut chars = s.chars();
        // `next()` yields `Some` only for a non-empty string, so an empty `s` is never "safe".
        chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    // A reserved keyword must be quoted even though it matches the identifier pattern.
    let is_safe = matches_pattern && RESERVED_KEYWORDS.binary_search(&s).is_err();
    if is_safe {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' {
            out.push('"');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The upper case of `c` as one character: its upper case when that is one character, else `c`
/// itself, so `upper('ß')` keeps `ß` rather than growing to `SS`.
fn upper_char(c: char) -> char {
    let mut mapped = c.to_uppercase();
    match (mapped.next(), mapped.next()) {
        (Some(one), None) => one,
        _ => c,
    }
}

/// The lower case of `c` as one character: its lower case when that is one character, else the
/// first character of it (`İ` lowers to `i`).
fn lower_char(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// `INITCAP(s)` — upper-case the first letter of each word and lower-case the rest. A word
/// boundary is any non-alphanumeric character.
fn initcap(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut at_word_start = true;
    for c in s.chars() {
        if c.is_alphanumeric() {
            out.push(if at_word_start {
                upper_char(c)
            } else {
                lower_char(c)
            });
            at_word_start = false;
        } else {
            out.push(c);
            at_word_start = true;
        }
    }
    out
}

/// `TRANSLATE(s, from, to)` — replace each character of `s` found in `from` with the character at the
/// same position in `to`, dropping it when `to` is shorter. The first occurrence in `from`
/// wins for a repeated character.
fn translate(s: &str, from: &str, to: &str) -> String {
    let to: Vec<char> = to.chars().collect();
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match from.chars().position(|f| f == c) {
            Some(i) => {
                if let Some(repl) = to.get(i) {
                    out.push(*repl);
                }
            },
            None => out.push(c),
        }
    }
    out
}

/// The `i64` value of math argument `i` (`0` for a non-integer / missing argument, which the analyzer
/// rules out for `GCD`/`LCM`).
fn int_arg(vals: &[ast::Value], i: usize) -> i64 {
    match vals.get(i) {
        Some(ast::Value::Int(n)) => *n,
        _ => 0,
    }
}

/// The greatest common divisor magnitude of two integers, as an unsigned value; `gcd(0, 0) = 0`.
/// Unsigned so `gcd(i64::MIN, 0)` — whose magnitude is `2^63`, one past `i64::MAX` — is computed
/// without overflow before the caller range-checks it.
const fn int_gcd_magnitude(a: i64, b: i64) -> u64 {
    let (mut a, mut b) = (a.unsigned_abs(), b.unsigned_abs());
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Greatest common divisor of two integers (always non-negative); `gcd(0, 0) = 0`. A result past
/// `i64::MAX` — only `gcd(i64::MIN, 0)`, whose value is `2^63` — is out of range and errors rather
/// than saturating to a wrong answer.
fn int_gcd(a: i64, b: i64) -> Result<i64, Error> {
    i64::try_from(int_gcd_magnitude(a, b)).map_err(|_| Error::IntegerOutOfRange)
}

/// Least common multiple of two integers (non-negative); `0` if either operand is `0`. A product
/// past `i64::MAX` is out of range and errors rather than saturating to a wrong answer.
fn int_lcm(a: i64, b: i64) -> Result<i64, Error> {
    if a == 0 || b == 0 {
        return Ok(0);
    }
    // `g` divides both operands, so `|a| / g` is exact; the multiply is done in `i128` and
    // range-checked back into `i64`.
    let g = i128::from(int_gcd_magnitude(a, b));
    let product = (i128::from(a).abs() / g) * i128::from(b).abs();
    i64::try_from(product).map_err(|_| Error::IntegerOutOfRange)
}

/// Argument `i` as a [`Decimal`](crate::numeric::Decimal) when it is a `NUMERIC` or integer value
/// (an integer widens to scale 0); `None` for a `FLOAT`. Drives `LN`/`LOG`/`LOG10`'s numeric-vs-float
/// dispatch.
fn arg_decimal(vals: &[ast::Value], i: usize) -> Option<crate::numeric::Decimal> {
    match vals.get(i)? {
        ast::Value::Numeric(d) => Some(*d),
        ast::Value::Int(n) => Some(crate::numeric::Decimal::from_i64(*n)),
        _ => None,
    }
}

/// Evaluate a numeric math built-in. Arguments are already NULL-checked and numeric. The
/// power/transcendental/trig functions compute in `f64` and return `FLOAT`; the type-preserving
/// functions (`ABS`/`CEIL`/`FLOOR`/`SIGN`/`ROUND`/`MOD`) dispatch on the operand's value type.
/// `LN`/`LOG`/`LOG10` return an exact `NUMERIC` for a numeric/int argument and the `f64` form for a
/// float.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-function dispatch; length tracks the math built-in set"
)]
fn eval_math(func: ast::ScalarFunc, vals: &[ast::Value]) -> Result<ast::Value, Error> {
    use ast::ScalarFunc as F;
    use ast::Value::Float;
    // `f64` view of argument `i` (0.0 for a missing argument, which arity-checking rules out).
    let f = |i: usize| vals.get(i).map_or(0.0, to_f64);
    // A math function out of its domain raises (matching the standard) rather than returning a silent
    // `NaN`/`±inf` that would propagate through later arithmetic.
    let domain = |msg: &str| Error::ArgumentOutOfDomain(msg.to_owned());
    // The standard logarithm-domain message: zero and negative inputs differ.
    let log_domain = |x: f64| {
        domain(if x == 0.0 {
            "cannot take logarithm of zero"
        } else {
            "cannot take logarithm of a negative number"
        })
    };
    Ok(match func {
        F::Sqrt => {
            let x = f(0);
            if x < 0.0 {
                return Err(domain("cannot take square root of a negative number"));
            }
            Float(x.sqrt())
        },
        F::Ln | F::Log10 => {
            // A numeric/int argument yields an exact NUMERIC; a float uses the f64 form.
            if let Some(dx) = arg_decimal(vals, 0) {
                let out = if func == F::Log10 {
                    crate::numeric_ln::log10(&dx)
                } else {
                    crate::numeric_ln::ln(&dx)
                };
                return out
                    .map(ast::Value::Numeric)
                    .ok_or_else(|| log_domain(dx.to_f64()));
            }
            let x = f(0);
            if x <= 0.0 {
                return Err(log_domain(x));
            }
            Float(if func == F::Log10 { x.log10() } else { x.ln() })
        },
        F::Exp => Float(f(0).exp()),
        F::Sin => Float(f(0).sin()),
        F::Cos => Float(f(0).cos()),
        F::Tan => Float(f(0).tan()),
        // ASIN/ACOS are defined only on [-1, 1]; outside it the standard raises.
        F::Asin => {
            let x = f(0);
            if !(-1.0..=1.0).contains(&x) {
                return Err(domain("input is out of range"));
            }
            Float(x.asin())
        },
        F::Acos => {
            let x = f(0);
            if !(-1.0..=1.0).contains(&x) {
                return Err(domain("input is out of range"));
            }
            Float(x.acos())
        },
        F::Atan => Float(f(0).atan()),
        F::Atan2 => Float(f(0).atan2(f(1))),
        // COT = 1/tan; tan(0) is finite so this yields ±inf at multiples of pi, matching f64 semantics.
        F::Cot => Float(f(0).tan().recip()),
        // CBRT via the libm cube root. The reference engine computes pow(|x|, 1/3), whose last-ulp
        // rounding is platform-libm-specific (glibc: cbrt(27) = 3.0000000000000004; this route: the
        // exact 3) — a 1-ulp cross-platform artifact, not reproducible bit-for-bit, documented as a
        // known differential divergence.
        F::Cbrt => Float(f(0).cbrt()),
        F::Sinh => Float(f(0).sinh()),
        F::Cosh => Float(f(0).cosh()),
        F::Tanh => Float(f(0).tanh()),
        F::Asinh => Float(f(0).asinh()),
        F::Acosh => Float(f(0).acosh()),
        F::Atanh => Float(f(0).atanh()),
        // GCD/LCM operate on the integer values; non-Int operands are impossible after analysis. A
        // result past the 64-bit range errors (matching the reference engine) rather than saturating.
        F::Gcd => ast::Value::Int(int_gcd(int_arg(vals, 0), int_arg(vals, 1))?),
        F::Lcm => ast::Value::Int(int_lcm(int_arg(vals, 0), int_arg(vals, 1))?),
        // DIV(a, b) is the integer quotient truncated toward zero; a zero divisor is an error, and
        // the `i64::MIN / -1` overflow errors rather than wrapping.
        F::Div => {
            let divisor = int_arg(vals, 1);
            if divisor == 0 {
                return Err(Error::DivisionByZero);
            }
            let quotient = int_arg(vals, 0)
                .checked_div(divisor)
                .ok_or(Error::IntegerOutOfRange)?;
            ast::Value::Int(quotient)
        },
        F::Degrees => Float(f(0).to_degrees()),
        F::Radians => Float(f(0).to_radians()),
        // POWER is out of domain for a negative base with a non-integer exponent (a complex result)
        // and for a zero base with a negative exponent (undefined) — errors, not a silent NaN/±inf.
        F::Power => {
            let (base, exp) = (f(0), f(1));
            if base < 0.0 && exp.fract() != 0.0 {
                return Err(domain(
                    "a negative number raised to a non-integer power yields a complex result",
                ));
            }
            if base == 0.0 && exp < 0.0 {
                return Err(domain("zero raised to a negative power is undefined"));
            }
            Float(base.powf(exp))
        },
        // LOG(x) = base-10; LOG(b, x) = base-b (args ordered base then value, per SQL). A non-positive
        // value is out of domain; a base ≤ 0 or = 1 has no logarithm (base 1 would divide by zero).
        F::Log if vals.len() <= 1 => {
            // Base-10 log. Numeric for a numeric/int argument.
            if let Some(dx) = arg_decimal(vals, 0) {
                return crate::numeric_ln::log10(&dx)
                    .map(ast::Value::Numeric)
                    .ok_or_else(|| log_domain(dx.to_f64()));
            }
            let x = f(0);
            if x <= 0.0 {
                return Err(log_domain(x));
            }
            Float(x.log10())
        },
        F::Log => {
            // Two-argument LOG(base, value): NUMERIC when both operands are numeric/int.
            if let (Some(db), Some(dx)) = (arg_decimal(vals, 0), arg_decimal(vals, 1)) {
                if dx.mantissa <= 0 {
                    return Err(log_domain(dx.to_f64()));
                }
                return crate::numeric_ln::log_base(&db, &dx)
                    .map(ast::Value::Numeric)
                    .ok_or_else(|| domain("logarithm base must be positive and not 1"));
            }
            let (base, x) = (f(0), f(1));
            if x <= 0.0 {
                return Err(log_domain(x));
            }
            if base <= 0.0 || (base - 1.0).abs() < f64::EPSILON {
                return Err(domain("logarithm base must be positive and not 1"));
            }
            Float(x.log(base))
        },
        F::Abs => math_abs(vals.first())?,
        F::Sign => math_sign(vals.first()),
        F::Ceil => math_floor_ceil(vals.first(), true),
        F::Floor => math_floor_ceil(vals.first(), false),
        F::Round => math_round(vals)?,
        F::Trunc => math_trunc(vals),
        F::Mod => math_mod(vals.first(), vals.get(1))?,
        // Non-math func routed here is impossible after analysis.
        _ => ast::Value::Null,
    })
}

/// `ABS` preserving the numeric type. `ABS(i64::MIN)` overflows (no positive `i64` for it) and
/// errors rather than wrapping to a negative result; `FLOAT`/`NUMERIC` are exact.
fn math_abs(v: Option<&ast::Value>) -> Result<ast::Value, Error> {
    Ok(match v {
        Some(ast::Value::Int(i)) => {
            ast::Value::Int(i.checked_abs().ok_or(Error::IntegerOutOfRange)?)
        },
        Some(ast::Value::Float(x)) => ast::Value::Float(x.abs()),
        Some(ast::Value::Numeric(d)) => {
            ast::Value::Numeric(if d.mantissa < 0 { d.neg() } else { *d })
        },
        _ => ast::Value::Null,
    })
}

/// `SIGN` (`-1`/`0`/`1`) preserving the numeric type. `SIGN(0.0)` is `0.0`, and `SIGN(NaN)` is `0`
/// (matching the reference engine — not `NaN`, and not f64 `signum`'s `±1.0`).
fn math_sign(v: Option<&ast::Value>) -> ast::Value {
    match v {
        Some(ast::Value::Int(i)) => ast::Value::Int(i.signum()),
        Some(ast::Value::Float(x)) => ast::Value::Float(if *x == 0.0 || x.is_nan() {
            0.0
        } else {
            x.signum()
        }),
        Some(ast::Value::Numeric(d)) if d.is_nan() => ast::Value::Numeric(*d),
        Some(ast::Value::Numeric(d)) => {
            let s = match d.compare(&crate::numeric::Decimal::ZERO) {
                Ordering::Less => -1,
                Ordering::Equal => 0,
                Ordering::Greater => 1,
            };
            ast::Value::Numeric(crate::numeric::Decimal::from_i64(s))
        },
        _ => ast::Value::Null,
    }
}

/// `CEIL`/`FLOOR` preserving the numeric type. Integers are returned unchanged; floats use the libm
/// rounding; `NUMERIC` rounds toward `+∞`/`-∞` exactly via Euclidean division of the mantissa.
fn math_floor_ceil(v: Option<&ast::Value>, ceil: bool) -> ast::Value {
    match v {
        Some(ast::Value::Int(i)) => ast::Value::Int(*i),
        Some(ast::Value::Float(x)) => ast::Value::Float(if ceil { x.ceil() } else { x.floor() }),
        Some(ast::Value::Numeric(d)) => numeric_floor_ceil(d, ceil),
        _ => ast::Value::Null,
    }
}

/// Round a [`crate::numeric::Decimal`] toward `+∞` (ceil) or `-∞` (floor) to a whole number.
fn numeric_floor_ceil(d: &crate::numeric::Decimal, ceil: bool) -> ast::Value {
    use crate::numeric::Decimal;
    if d.is_nan() {
        return ast::Value::Numeric(*d);
    }
    if d.scale == 0 {
        return ast::Value::Numeric(*d);
    }
    let Some(p) = 10i128.checked_pow(u32::from(d.scale)) else {
        return ast::Value::Numeric(*d);
    };
    // Euclidean division floors toward -∞ for a positive divisor; ceil is `-floor(-x)`.
    let q = if ceil {
        (-d.mantissa)
            .div_euclid(p)
            .checked_neg()
            .unwrap_or(i128::MAX)
    } else {
        d.mantissa.div_euclid(p)
    };
    ast::Value::Numeric(Decimal {
        mantissa: q,
        scale: 0,
    })
}

/// `ROUND(x [, d])` preserving the numeric type. Default 0 places; a `NUMERIC` rescales exactly, a
/// `FLOAT` rounds via scaling, an `INT` is returned unchanged.
fn math_round(vals: &[ast::Value]) -> Result<ast::Value, Error> {
    let places = match vals.get(1) {
        Some(ast::Value::Int(d)) => *d,
        _ => 0,
    };
    Ok(match vals.first() {
        Some(ast::Value::Int(i)) => ast::Value::Int(*i),
        Some(ast::Value::Float(x)) => {
            // A FLOAT rounds half-to-even (banker's rounding), matching the reference engine's
            // `round(double precision)` — `round(2.5) = 2`, `round(3.5) = 4` — unlike the NUMERIC
            // path, which rounds half-away-from-zero.
            let scale = 10f64.powi(i32::try_from(places).unwrap_or(0));
            ast::Value::Float((x * scale).round_ties_even() / scale)
        },
        Some(ast::Value::Numeric(d)) => ast::Value::Numeric(
            numeric_round(d, places)
                .ok_or_else(|| Error::ArgumentOutOfDomain("numeric round overflow".to_owned()))?,
        ),
        _ => ast::Value::Null,
    })
}

/// Round a [`crate::numeric::Decimal`] half-away-from-zero to `places` fractional digits. A negative
/// `places` rounds to the left of the decimal point (`round(1234.5, -2) = 1200`), matching the
/// reference engine — the result is then a whole number (scale 0). `None` on overflow.
fn numeric_round(d: &crate::numeric::Decimal, places: i64) -> Option<crate::numeric::Decimal> {
    use crate::numeric::Decimal;
    if d.is_nan() {
        return Some(*d);
    }
    if places >= 0 {
        let target = u8::try_from(places).unwrap_or(crate::numeric::MAX_SCALE);
        return d.rescale(target);
    }
    // Round at the 10^n place (n = -places): q = round(mantissa / 10^(scale + n)), result = q * 10^n.
    let n = u32::try_from(places.unsigned_abs()).ok()?;
    let shed = u32::from(d.scale).checked_add(n)?;
    let divisor = 10i128.checked_pow(shed)?;
    let quotient = d.mantissa / divisor;
    let remainder = d.mantissa % divisor;
    let rounded = if remainder.unsigned_abs() * 2 >= divisor.unsigned_abs() {
        quotient + d.mantissa.signum()
    } else {
        quotient
    };
    let mantissa = rounded.checked_mul(10i128.checked_pow(n)?)?;
    Some(Decimal { mantissa, scale: 0 })
}

/// `TRUNC(x [, d])` truncating toward zero to `d` decimal places (default 0), preserving the numeric
/// type. Unlike [`math_round`] the discarded fraction is dropped, not rounded. A negative `d`
/// truncates to the left of the decimal point (`trunc(1234.56, -2) = 1200`), matching the reference
/// engine.
fn math_trunc(vals: &[ast::Value]) -> ast::Value {
    let places = match vals.get(1) {
        Some(ast::Value::Int(d)) => *d,
        _ => 0,
    };
    match vals.first() {
        Some(ast::Value::Int(i)) => ast::Value::Int(*i),
        Some(ast::Value::Float(x)) => {
            let scale = 10f64.powi(i32::try_from(places).unwrap_or(0));
            ast::Value::Float((x * scale).trunc() / scale)
        },
        Some(ast::Value::Numeric(d)) => numeric_trunc(d, places),
        _ => ast::Value::Null,
    }
}

/// Truncate a [`crate::numeric::Decimal`] toward zero to `places` fractional digits. `i128` division
/// truncates toward zero — exactly the `TRUNC` semantics. A negative `places` truncates to the left
/// of the point (result scale 0); overflow falls back to the unchanged value (a no-panic guard for an
/// absurd place count).
fn numeric_trunc(d: &crate::numeric::Decimal, places: i64) -> ast::Value {
    use crate::numeric::Decimal;
    if d.is_nan() {
        return ast::Value::Numeric(*d);
    }
    if places < 0 {
        // Drop every digit below the 10^n place (n = -places): mantissa / 10^(scale + n) * 10^n.
        let Some(shed) = u32::try_from(places.unsigned_abs())
            .ok()
            .and_then(|n| u32::from(d.scale).checked_add(n))
        else {
            return ast::Value::Numeric(*d);
        };
        let n = shed - u32::from(d.scale);
        let (Some(div), Some(mul)) = (10i128.checked_pow(shed), 10i128.checked_pow(n)) else {
            return ast::Value::Numeric(*d);
        };
        return (d.mantissa / div).checked_mul(mul).map_or_else(
            || ast::Value::Numeric(*d),
            |mantissa| ast::Value::Numeric(Decimal { mantissa, scale: 0 }),
        );
    }
    let target = u8::try_from(places).unwrap_or(u8::MAX);
    if d.scale <= target {
        return ast::Value::Numeric(*d);
    }
    let Some(div) = 10i128.checked_pow(u32::from(d.scale - target)) else {
        return ast::Value::Numeric(*d);
    };
    ast::Value::Numeric(Decimal {
        mantissa: d.mantissa / div,
        scale: target,
    })
}

/// `MOD(x, y)` preserving the unified numeric type: `FLOAT` remainder, exact `NUMERIC` remainder, or
/// integer remainder. Division by zero is rejected.
fn math_mod(a: Option<&ast::Value>, b: Option<&ast::Value>) -> Result<ast::Value, Error> {
    use crate::numeric::Decimal;
    let (Some(a), Some(b)) = (a, b) else {
        return Ok(ast::Value::Null);
    };
    if matches!(a, ast::Value::Float(_)) || matches!(b, ast::Value::Float(_)) {
        let divisor = to_f64(b);
        if divisor == 0.0 {
            return Err(Error::DivisionByZero);
        }
        return Ok(ast::Value::Float(to_f64(a) % divisor));
    }
    if matches!(a, ast::Value::Numeric(_)) || matches!(b, ast::Value::Numeric(_)) {
        let to_dec = |v: &ast::Value| match v {
            ast::Value::Numeric(d) => Some(*d),
            ast::Value::Int(i) => Some(Decimal::from_i64(*i)),
            _ => None,
        };
        let (Some(da), Some(db)) = (to_dec(a), to_dec(b)) else {
            return Ok(ast::Value::Null);
        };
        if db.is_zero() {
            return Err(Error::DivisionByZero);
        }
        return Ok(ast::Value::Numeric(da.checked_rem(&db).ok_or_else(
            || Error::ArgumentOutOfDomain("numeric mod overflow".to_owned()),
        )?));
    }
    if let (ast::Value::Int(x), ast::Value::Int(y)) = (a, b) {
        if *y == 0 {
            return Err(Error::DivisionByZero);
        }
        // `i64::MIN % -1` overflows (the quotient does); error rather than wrap.
        return Ok(ast::Value::Int(
            x.checked_rem(*y).ok_or(Error::IntegerOutOfRange)?,
        ));
    }
    Ok(ast::Value::Null)
}

/// `FACTORIAL(n)` — `n!` as an `INT`. A negative argument is undefined (error), and any
/// `n > 20` overflows `i64` (`checked_mul` surfaces this as an error rather than wrapping).
fn factorial(n: i64) -> Result<ast::Value, Error> {
    if n < 0 {
        return Err(Error::ArgumentOutOfDomain(
            "factorial of a negative number is undefined".to_owned(),
        ));
    }
    let mut acc: i64 = 1;
    for k in 2..=n {
        acc = acc.checked_mul(k).ok_or_else(|| {
            Error::ArgumentOutOfDomain(format!("factorial({n}) overflows a 64-bit integer"))
        })?;
    }
    Ok(ast::Value::Int(acc))
}

/// `WIDTH_BUCKET(operand, low, high, count)` — the 1-based histogram bucket `operand` lands in
/// across `count` equi-width buckets spanning `[low, high)` (SQL:2003). Returns `0` below the
/// range and `count + 1` at/above it; the bounds may be given in descending order. Errors on a
/// non-positive `count`, equal bounds, or a NaN argument (matching the standard's domain rules).
fn width_bucket(operand: f64, low: f64, high: f64, count: i64) -> Result<ast::Value, Error> {
    if count <= 0 {
        return Err(Error::InvalidParameterValue(
            "width_bucket: count must be greater than zero".to_owned(),
        ));
    }
    if operand.is_nan() || low.is_nan() || high.is_nan() {
        return Err(Error::InvalidParameterValue(
            "width_bucket: operand and bounds must not be NaN".to_owned(),
        ));
    }
    if low == high {
        return Err(Error::InvalidParameterValue(
            "width_bucket: lower bound must not equal upper bound".to_owned(),
        ));
    }
    // The interior buckets land in 1..=count, so the `floor()` result is bounded by `count` and the
    // `as i64` truncation cannot lose magnitude.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "bucket index is bounded by count; floor() stays within i64"
    )]
    let bucket = if low < high {
        if operand < low {
            0
        } else if operand >= high {
            count + 1
        } else {
            1 + ((operand - low) / (high - low) * count as f64).floor() as i64
        }
    } else if operand > low {
        0
    } else if operand <= high {
        count + 1
    } else {
        1 + ((low - operand) / (low - high) * count as f64).floor() as i64
    };
    Ok(ast::Value::Int(bucket))
}

/// Character count of `s` as an `i64` (saturating; strings never approach `i64::MAX` characters).
fn char_len(s: &str) -> i64 {
    i64::try_from(s.chars().count()).unwrap_or(i64::MAX)
}

/// 1-based `SUBSTRING` over characters. For the 3-argument form the result window is
/// `[start, start + length)`; positions before 1 are clipped but still consume the window, matching
/// SQL semantics (`SUBSTRING('abcdef', -2, 5)` → `'ab'`). A negative `length` is an error.
fn substring(s: &str, start: i64, length: Option<i64>) -> Result<ast::Value, Error> {
    let chars: Vec<char> = s.chars().collect();
    let n = char_len(s);
    let end_excl = match length {
        Some(l) => {
            if l < 0 {
                return Err(Error::InvalidParameterValue(
                    "SUBSTRING length must be non-negative".to_owned(),
                ));
            }
            start.saturating_add(l)
        },
        None => n.saturating_add(1),
    };
    let real_start = start.max(1);
    let real_end = end_excl.min(n.saturating_add(1));
    if real_end <= real_start {
        return Ok(ast::Value::Text(String::new()));
    }
    let lo = usize::try_from(real_start - 1).unwrap_or(0);
    let hi = usize::try_from(real_end - 1).unwrap_or(0);
    let out: String = chars
        .get(lo..hi)
        .map(|sl| sl.iter().collect())
        .unwrap_or_default();
    Ok(ast::Value::Text(out))
}

/// Replace every occurrence of `from` in `s` with `to`. An empty `from` leaves `s` unchanged (SQL
/// semantics; avoids the per-character insertion `str::replace` would otherwise do).
fn replace(s: &str, from: &str, to: &str) -> String {
    if from.is_empty() {
        return s.to_owned();
    }
    s.replace(from, to)
}

/// 1-based character index of the first occurrence of `sub` in `hay`, or `0` if absent. An empty
/// `sub` matches at position 1 (SQL semantics).
fn position(sub: &str, hay: &str) -> i64 {
    if sub.is_empty() {
        return 1;
    }
    hay.find(sub).map_or(0, |byte_idx| {
        hay.get(..byte_idx).map_or(0, |prefix| {
            i64::try_from(prefix.chars().count() + 1).unwrap_or(i64::MAX)
        })
    })
}

/// Pad (or truncate) `s` to `target_len` characters using `fill`. A non-positive length yields the
/// empty string; an input at least as long as the target is truncated to its first `target_len`
/// characters; an empty `fill` cannot extend a short input, so it is returned unchanged.
/// At most how many bytes [`pad`] makes: the text kept, and padding of the widest fill character.
fn padded_len(s: &str, target_len: i64, fill: &str) -> usize {
    let target = usize::try_from(target_len).unwrap_or(0);
    let widest = fill.chars().map(char::len_utf8).max().unwrap_or(0);
    s.len().saturating_add(target.saturating_mul(widest))
}

fn pad(s: &str, target_len: i64, fill: &str, side: PadSide) -> String {
    let target = usize::try_from(target_len).unwrap_or(0);
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= target {
        return chars.into_iter().take(target).collect();
    }
    let fill_chars: Vec<char> = fill.chars().collect();
    if fill_chars.is_empty() {
        return chars.into_iter().collect();
    }
    let pad_needed = target - chars.len();
    let padding = fill_chars.into_iter().cycle().take(pad_needed);
    match side {
        PadSide::Left => padding.chain(chars).collect(),
        PadSide::Right => chars.into_iter().chain(padding).collect(),
    }
}

/// Strip characters from the leading/trailing side(s) of `s`. With no explicit `set` the reference
/// engine strips only the ASCII space (0x20) — tabs, newlines and other whitespace are kept — so the
/// default set is a single space. An explicit `set` strips any character it contains.
fn trim(s: &str, set: Option<&str>, side: TrimSide) -> String {
    let set = set.unwrap_or(" ");
    let in_set = |c: char| set.contains(c);
    match side {
        TrimSide::Left => s.trim_start_matches(in_set),
        TrimSide::Right => s.trim_end_matches(in_set),
        TrimSide::Both => s.trim_matches(in_set),
    }
    .to_owned()
}

/// Return the first non-NULL argument; `NULL` if every argument is `NULL`.
/// Widen a numeric value to a type-unifying node's declared numeric type.
///
/// A `CASE`/`COALESCE` whose branches mix numerics is typed by `unify_result_ty` (FLOAT dominates,
/// then NUMERIC over INT), but each branch evaluates to its own value variant — so the chosen value
/// can be a different numeric variant than the node's declared type (e.g. a `FLOAT`-typed
/// `COALESCE(f, 0.5)` returning the `NUMERIC` literal `0.5`). Coercing here makes the value match
/// the declared type, so the row and vectorized paths agree and downstream typed-column conversion
/// sees the expected variant. A no-op when the value already matches (the common case) or for
/// non-numeric types.
fn coerce_numeric_to(v: ast::Value, ty: ColumnType) -> ast::Value {
    match (&v, ty) {
        (ast::Value::Int(i), ColumnType::Float) => ast::Value::Float(*i as f64),
        (ast::Value::Numeric(d), ColumnType::Float) => ast::Value::Float(d.to_f64()),
        (ast::Value::Int(i), ColumnType::Numeric { .. }) => {
            ast::Value::Numeric(crate::numeric::Decimal::from_i64(*i))
        },
        _ => v,
    }
}

fn eval_coalesce(args: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    for arg in args {
        let v = eval(arg, row)?;
        if !matches!(v, ast::Value::Null) {
            return Ok(v);
        }
    }
    Ok(ast::Value::Null)
}

/// Enforce the standard rectangular-array rule on a freshly-built array's elements: a
/// multidimensional array (some element is itself an array) must have **every** element be a
/// non-null array of the **same** length, recursively. A ragged `ARRAY[[1,2],[3]]`, or a mix of
/// array and scalar/NULL sub-arrays, is a loud error — never a silently jagged value. A plain scalar
/// array (no element is an array) is unconstrained.
fn check_rectangular_array(values: &[ast::Value]) -> Result<(), Error> {
    if !values.iter().any(|v| matches!(v, ast::Value::Array(_))) {
        return Ok(());
    }
    let ragged = |detail: &str| Error::InvalidValue {
        ty: ColumnType::Array(nusadb_core::engine::ArrayElem::Int),
        value: format!("multidimensional array {detail}"),
    };
    let mut expected: Option<usize> = None;
    for v in values {
        let ast::Value::Array(sub) = v else {
            return Err(ragged("must not mix array and non-array elements"));
        };
        match expected {
            None => expected = Some(sub.len()),
            Some(n) if n != sub.len() => {
                return Err(ragged("must have sub-arrays of matching length"));
            },
            Some(_) => {},
        }
        check_rectangular_array(sub)?;
    }
    Ok(())
}

/// Whether an array value is multidimensional (some element is itself an array). Used to loud-reject
/// the array operations that are undefined over multiple dimensions (element search /
/// append / overlap), rather than compute a silently wrong answer.
fn array_is_multidim(items: &[ast::Value]) -> bool {
    items.iter().any(|v| matches!(v, ast::Value::Array(_)))
}

/// Loud-reject a multidimensional array operand for an operation defined only over one
/// dimension (or whose multidimensional result the engine does not yet keep rectangular). A
/// non-array or one-dimensional operand passes through.
fn reject_multidim_operand(left: &ast::Value, right: &ast::Value, op: &str) -> Result<(), Error> {
    for v in [left, right] {
        if let ast::Value::Array(items) = v
            && array_is_multidim(items)
        {
            return Err(Error::Unsupported(format!(
                "{op} is not supported on multidimensional arrays"
            )));
        }
    }
    Ok(())
}

/// Append every scalar (leaf) element of a possibly-multidimensional array to `out`, in row-major
/// order — the flattening `unnest` / `array_to_string` apply to a multidimensional array
/// (`[[1,2],[3,4]]` flattens to `1,2,3,4`). NULL leaves are kept.
pub(super) fn flatten_array_into(items: &[ast::Value], out: &mut Vec<ast::Value>) {
    for v in items {
        match v {
            ast::Value::Array(inner) => flatten_array_into(inner, out),
            other => out.push(other.clone()),
        }
    }
}

/// The dimension lengths of a rectangular (multidimensional) array value: `[[1,2],[3,4]]` → `[2, 2]`,
/// `[1,2,3]` → `[3]`. Follows the first element down the nesting, which is exact because the
/// constructor ([`check_rectangular_array`]) guarantees every sub-array at each level has the same
/// length. An empty array has no dimensions (`[]`).
fn array_dimensions(items: &[ast::Value]) -> Vec<usize> {
    let mut dims = Vec::new();
    let mut level = items;
    loop {
        dims.push(level.len());
        match level.first() {
            Some(ast::Value::Array(inner)) => level = inner,
            _ => break,
        }
    }
    dims
}

/// Evaluate a 1-based array subscript `base[index]`. A `NULL` array or index yields `NULL`,
/// and an out-of-range index (including `< 1`) yields `NULL` per SQL array semantics.
fn eval_subscript(base: &TypedExpr, index: &TypedExpr, row: &Row) -> Result<ast::Value, Error> {
    let element = index_one_level(base, index, row)?;
    // A subscript that does not reach a scalar element — too few subscripts for the array's
    // dimensionality, e.g. a lone `a[i]` on a 2-D array — yields NULL, matching the standard array
    // rule. The analyzer typed this result as the scalar element (dimensionality is a value
    // property, not a type), so collapsing a still-array result to NULL keeps the value consistent
    // with that type instead of leaking a sub-array. A chained `a[i][j]` reaches the scalar and
    // returns it.
    if matches!(element, ast::Value::Array(_)) {
        return Ok(ast::Value::Null);
    }
    Ok(element)
}

/// Index one 1-based level of `base[index]`, returning the raw element — which may itself be a
/// sub-array when `base` is multidimensional. When `base` is itself a subscript (an inner link of a
/// chain like `a[i][j]`), it is indexed here too, letting the sub-array through so the outer level
/// can index into it; the outermost [`eval_subscript`] applies the "no scalar reached → NULL" rule.
fn index_one_level(base: &TypedExpr, index: &TypedExpr, row: &Row) -> Result<ast::Value, Error> {
    // Evaluate the base one level down: recurse through an inner subscript (keeping a sub-array
    // result), otherwise evaluate the array at the root of the chain normally.
    let base_v = match &base.kind {
        TypedExprKind::Subscript {
            base: inner,
            index: inner_index,
        } => index_one_level(inner, inner_index, row)?,
        _ => eval(base, row)?,
    };
    let index_v = eval(index, row)?;
    // A `point` subscript is 0-based: `p[0]` is X, `p[1]` is Y; any other index is NULL.
    if let (ast::Value::Geometry(crate::geometry::GeomVal::Point { x, y }), ast::Value::Int(i)) =
        (&base_v, &index_v)
    {
        return Ok(match i {
            0 => ast::Value::Float(*x),
            1 => ast::Value::Float(*y),
            _ => ast::Value::Null,
        });
    }
    let (ast::Value::Array(items), ast::Value::Int(i)) = (&base_v, &index_v) else {
        // NULL array / NULL index, or a base that did not reach an array (too many subscripts) → NULL.
        return Ok(ast::Value::Null);
    };
    // SQL arrays are 1-based; index 0 or negative, or past the end, is NULL (not an error).
    // `checked_sub` keeps `i == i64::MIN` from overflowing the 1-based → 0-based conversion.
    Ok((*i)
        .checked_sub(1)
        .and_then(|j| usize::try_from(j).ok())
        .and_then(|j| items.get(j))
        .cloned()
        .unwrap_or(ast::Value::Null))
}

/// Evaluate a `base[lower:upper]` array slice: a 1-based, inclusive sub-array. An omitted bound
/// defaults to the array's first (`lower`) / last (`upper`) element; bounds are clamped to the array
/// so an out-of-range slice yields the in-range overlap (or an empty array), matching SQL array
/// semantics. A `NULL` array or a present-but-`NULL` bound yields `NULL`.
fn eval_array_slice(
    base: &TypedExpr,
    lower: Option<&TypedExpr>,
    upper: Option<&TypedExpr>,
    row: &Row,
) -> Result<ast::Value, Error> {
    let ast::Value::Array(items) = eval(base, row)? else {
        return Ok(ast::Value::Null);
    };
    // Resolve an optional bound to a concrete 1-based index; a present-but-NULL bound makes the whole
    // slice NULL (like a NULL subscript), an absent bound uses `default`.
    let resolve = |b: Option<&TypedExpr>, default: i64| -> Result<Option<i64>, Error> {
        match b {
            None => Ok(Some(default)),
            Some(expr) => match eval(expr, row)? {
                ast::Value::Int(n) => Ok(Some(n)),
                ast::Value::Null => Ok(None),
                _ => Ok(Some(default)),
            },
        }
    };
    let len = i64::try_from(items.len()).unwrap_or(i64::MAX);
    let (Some(lo), Some(hi)) = (resolve(lower, 1)?, resolve(upper, len)?) else {
        return Ok(ast::Value::Null);
    };
    // Clamp to the 1-based `[1, len]` range, then take the inclusive span; `lo > hi` is empty.
    let lo = lo.max(1);
    let hi = hi.min(len);
    let slice = if lo > hi {
        Vec::new()
    } else {
        // `lo >= 1` and `hi <= len`, so both conversions are in range.
        let start = usize::try_from(lo - 1).unwrap_or(0);
        let end = usize::try_from(hi).unwrap_or(0);
        items.get(start..end).map(<[_]>::to_vec).unwrap_or_default()
    };
    Ok(ast::Value::Array(slice))
}

/// Runtime type conversion. `NULL` is preserved across any cast; otherwise
/// the supported coercions are: same-type identity; numeric widening / narrowing
/// between `Int` and `Float`; `Bool ↔ Int`; conversion to `Text` for any
/// scalar; and parsing `Text` into `Bool`/`Int`/`Float`. Unsupported pairs
/// (e.g. `Bool → Float`, anything involving `Bytes`/`Timestamp` non-trivially)
/// surface as `Error::Unsupported`.
fn eval_cast(
    expr: &TypedExpr,
    target: ColumnType,
    row: &Row,
    try_cast: bool,
) -> Result<ast::Value, Error> {
    let value = eval(expr, row)?;
    match cast_value(value, target) {
        // TRY_CAST/SAFE_CAST swallow a failed *conversion* (not an error from evaluating the
        // operand, which already propagated above) and yield NULL instead.
        Err(_) if try_cast => Ok(ast::Value::Null),
        result => result,
    }
}

/// Cast a single already-evaluated [`ast::Value`] to `target`.
///
/// Shared by `CAST(expr AS type)` evaluation and the `ALTER COLUMN … TYPE` row
/// rewrite. `NULL` casts to `NULL` for every target; an impossible conversion
/// (e.g. non-numeric text into `INT`) surfaces as a typed error rather than a
/// silent default.
#[allow(
    clippy::too_many_lines,
    reason = "one arm per (value, target) type pair; flatter than dispatching to per-type helpers"
)]
pub(crate) fn cast_value(value: ast::Value, target: ColumnType) -> Result<ast::Value, Error> {
    if matches!(value, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    // array -> array: cast each leaf to the target element type (`ARRAY['1']::INT[]` is an int
    // array, not a relabelled text array), recursing into a multidimensional value's sub-arrays.
    // Taken by value ahead of the borrowing match below so the vector moves instead of cloning.
    // The value is converted against the physical target (a length-checked `VARCHAR(n)`/`CHAR(n)` cast
    // is desugared to `substring(cast(x AS text), 1, n)` in the parser and never reaches here, so
    // collapsing VarChar/Char → Text is harmless). The *declared* width is kept so a narrowing integer
    // cast can enforce its range below.
    let declared = target;
    // `json` keeps the text it is given, `jsonb` the canonical form. A `json` value is its text
    // for a text target and itself for a `json` one; for any other target it is first the `jsonb`
    // value it spells. A text becomes `json` once it validates; anything else becomes `json` as
    // the text of the `jsonb` value it casts to, as the reference's `jsonb` to `json` cast gives.
    let value = match value {
        ast::Value::JsonText(text) => match declared {
            ColumnType::Json => return Ok(ast::Value::JsonText(text)),
            _ if declared.physical() == ColumnType::Text => return Ok(ast::Value::Text(text)),
            _ => {
                let _tree = hold_tree(crate::json::tree_size(&text))?;
                ast::Value::Json(
                    crate::json::canonicalize(&text)
                        .ok_or_else(|| invalid_cast(&text, ColumnType::Jsonb))?,
                )
            },
        },
        ast::Value::Text(text) if declared == ColumnType::Json => {
            return if crate::json_text::validate(&text) {
                Ok(ast::Value::JsonText(text))
            } else {
                Err(invalid_cast(&text, ColumnType::Json))
            };
        },
        other if declared == ColumnType::Json => {
            return Ok(match cast_value(other, ColumnType::Jsonb)? {
                ast::Value::Json(canonical) => {
                    ast::Value::JsonText(crate::json::display_form(&canonical))
                },
                other => other,
            });
        },
        other => other,
    };
    let target = target.physical();
    let value = match (value, target) {
        (ast::Value::Array(items), ColumnType::Array(elem)) => {
            check_rectangular_array(&items)?;
            return Ok(ast::Value::Array(cast_array_tokens(
                items,
                element_cast_type(elem),
            )?));
        },
        (other, _) => other,
    };
    let result = match (&value, target) {
        // Identity casts (incl. the temporal + UUID types).
        (ast::Value::Bool(_), ColumnType::Bool)
        | (ast::Value::Int(_), ColumnType::Int)
        | (ast::Value::Float(_), ColumnType::Float)
        | (ast::Value::Text(_), ColumnType::Text)
        | (ast::Value::Date(_), ColumnType::Date)
        | (ast::Value::Time(_), ColumnType::Time)
        | (ast::Value::TimeTz(_), ColumnType::TimeTz)
        | (ast::Value::Timestamp(_), ColumnType::Timestamp)
        | (ast::Value::TimestampTz(_), ColumnType::TimestampTz)
        | (ast::Value::Uuid(_), ColumnType::Uuid)
        | (ast::Value::Macaddr(_), ColumnType::Macaddr)
        | (ast::Value::Macaddr8(_), ColumnType::Macaddr8)
        | (ast::Value::Json(_), ColumnType::Json)
        | (ast::Value::Tsvector(_), ColumnType::Tsvector)
        | (ast::Value::Tsquery(_), ColumnType::Tsquery)
        | (ast::Value::Xml(_), ColumnType::Xml)
        | (ast::Value::Interval(_), ColumnType::Interval)
        | (ast::Value::Bytes(_), ColumnType::Bytes) => Ok(value),
        // GEOMETRY casts to the same geometric kind unchanged; a different kind is a cast error
        // (caught by the fallthrough below).
        (ast::Value::Geometry(g), ColumnType::Geometry(kind)) if g.kind() == kind => Ok(value),
        // Numeric widening / narrowing.
        (ast::Value::Int(i), ColumnType::Float) => Ok(ast::Value::Float(*i as f64)),
        (ast::Value::Float(f), ColumnType::Int) => {
            // Round half-to-even (banker's rounding: `2.5`→2, `3.5`→4), then bounds-check. This is
            // how a floating-point value casts to an integer under the reference engine, and matches
            // IEEE-754's default rounding. A bare `*f as i64` saturates — NaN→0, ±inf/overflow→
            // i64::MIN/MAX — yielding a *wrong value as success*; SQL requires a non-finite or
            // out-of-range float→int cast to error. `[i64::MIN, 2^63)` is the exact representable
            // range; `2^63` itself (the rounded-up `i64::MAX as f64`) is out of range.
            let rounded = f.round_ties_even();
            if !rounded.is_finite()
                || rounded < i64::MIN as f64
                || rounded >= 9_223_372_036_854_775_808.0
            {
                return Err(invalid_cast(&f.to_string(), ColumnType::Int));
            }
            Ok(ast::Value::Int(rounded as i64))
        },
        // Bool ↔ Int.
        (ast::Value::Bool(b), ColumnType::Int) => Ok(ast::Value::Int(i64::from(*b))),
        (ast::Value::Int(i), ColumnType::Bool) => Ok(ast::Value::Bool(*i != 0)),
        // To Text.
        (ast::Value::Bool(b), ColumnType::Text) => Ok(ast::Value::Text(b.to_string())),
        (ast::Value::Int(i), ColumnType::Text) => Ok(ast::Value::Text(i.to_string())),
        (ast::Value::Float(f), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::display::format_float(*f)))
        },
        // From Text — a value that does not parse as the target is a data exception (a runtime value
        // error), not a static type mismatch, so it carries the invalid-representation code.
        // A text that spells an integer too large for any integer column is out of range (`22003`),
        // not malformed.
        (ast::Value::Text(s), ColumnType::Int) => {
            s.trim().parse::<i64>().map(ast::Value::Int).map_err(|e| {
                if matches!(
                    e.kind(),
                    std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow
                ) {
                    Error::NumericOutOfRange(format!(
                        "value \"{s}\" is out of range for type bigint"
                    ))
                } else {
                    invalid_cast(s, ColumnType::Int)
                }
            })
        },
        (ast::Value::Text(s), ColumnType::Float) => s
            .trim()
            .parse::<f64>()
            .map(ast::Value::Float)
            .map_err(|_| invalid_cast(s, ColumnType::Float)),
        // The full set of the reference engine's boolean string inputs (case-insensitive, surrounding whitespace ignored):
        // true/false, t/f, yes/no, y/n, on/off, 1/0.
        (ast::Value::Text(s), ColumnType::Bool) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "on" | "1" => Ok(ast::Value::Bool(true)),
            "false" | "f" | "no" | "n" | "off" | "0" => Ok(ast::Value::Bool(false)),
            _ => Err(invalid_cast(s, ColumnType::Bool)),
        },
        // Parse from text (`'2024-01-15'::DATE`, `CAST('…' AS UUID)`, …)
        (ast::Value::Text(s), ColumnType::Date) => date_from_text(s).map(ast::Value::Date),
        (ast::Value::Text(s), ColumnType::Time) => crate::temporal::parse_time(s)
            .map(ast::Value::Time)
            .ok_or_else(|| invalid_cast(s, ColumnType::Time)),
        (ast::Value::Text(s), ColumnType::TimeTz) => crate::temporal::parse_timetz(s)
            .map(ast::Value::TimeTz)
            .ok_or_else(|| invalid_cast(s, ColumnType::TimeTz)),
        (ast::Value::Text(s), ColumnType::Timestamp) => crate::temporal::parse_timestamp(s)
            .map(ast::Value::Timestamp)
            .ok_or_else(|| invalid_cast(s, ColumnType::Timestamp)),
        (ast::Value::Text(s), ColumnType::TimestampTz) => {
            crate::temporal::parse_timestamptz_at(s, super::statement_tz_offset_secs())
                .map(ast::Value::TimestampTz)
                .ok_or_else(|| invalid_cast(s, ColumnType::TimestampTz))
        },
        (ast::Value::Text(s), ColumnType::Uuid) => crate::temporal::parse_uuid(s)
            .map(ast::Value::Uuid)
            .ok_or_else(|| invalid_cast(s, ColumnType::Uuid)),
        (ast::Value::Text(s), ColumnType::Macaddr) => crate::macaddr::parse(s)
            .map(ast::Value::Macaddr)
            .ok_or_else(|| invalid_cast(s, ColumnType::Macaddr)),
        (ast::Value::Text(s), ColumnType::Macaddr8) => crate::macaddr8::parse(s)
            .map(ast::Value::Macaddr8)
            .ok_or_else(|| invalid_cast(s, ColumnType::Macaddr8)),
        // MACADDR (EUI-48) widens to MACADDR8 (EUI-64) by inserting `ff:fe` after the third byte.
        (ast::Value::Macaddr(m), ColumnType::Macaddr8) => {
            Ok(ast::Value::Macaddr8(crate::macaddr8::from_eui48(*m)))
        },
        // Text → GEOMETRY parses into the target's geometric kind.
        (ast::Value::Text(s), ColumnType::Geometry(kind)) => crate::geometry::parse(s, kind)
            .map(ast::Value::Geometry)
            .ok_or_else(|| invalid_cast(s, ColumnType::Geometry(kind))),
        (ast::Value::Text(s), ColumnType::Inet) => crate::inet::parse_inet(s)
            .map(ast::Value::Inet)
            .ok_or_else(|| invalid_cast(s, ColumnType::Inet)),
        (ast::Value::Text(s), ColumnType::Cidr) => crate::inet::parse_cidr(s)
            .map(ast::Value::Inet)
            .ok_or_else(|| invalid_cast(s, ColumnType::Cidr)),
        // inet/cidr -> inet drops the network flag; inet/cidr -> cidr masks host bits and sets it.
        (ast::Value::Inet(a), ColumnType::Inet) => Ok(ast::Value::Inet(a.to_inet())),
        (ast::Value::Inet(a), ColumnType::Cidr) => Ok(ast::Value::Inet(a.to_cidr())),
        (ast::Value::Inet(a), ColumnType::Text) => Ok(ast::Value::Text(a.format_cast_text())),
        // RANGE casts: text ↔ range, and an identity same-kind range.
        (ast::Value::Text(s), ColumnType::Range(kind)) => crate::range::parse(s, kind)
            .map(|r| ast::Value::Range(Box::new(r)))
            .ok_or_else(|| invalid_cast(s, ColumnType::Range(kind))),
        (ast::Value::Range(r), ColumnType::Text) => Ok(ast::Value::Text(r.format())),
        (ast::Value::Range(r), ColumnType::Range(k)) if r.kind == k => {
            Ok(ast::Value::Range(r.clone()))
        },
        // BIT casts pad/truncate (an explicit cast, unlike an assignment, adjusts the length).
        (ast::Value::Text(s), ColumnType::Bit(n)) => crate::bit::parse(s)
            .map(|b| ast::Value::Bit(crate::bit::fit(&b, n as usize)))
            .ok_or_else(|| invalid_cast(s, ColumnType::Bit(n))),
        (ast::Value::Text(s), ColumnType::VarBit(max)) => crate::bit::parse(s)
            .map(|b| ast::Value::Bit(crate::bit::truncate(&b, max.map(|n| n as usize))))
            .ok_or_else(|| invalid_cast(s, ColumnType::VarBit(max))),
        (ast::Value::Bit(b), ColumnType::Bit(n)) => {
            Ok(ast::Value::Bit(crate::bit::fit(b, n as usize)))
        },
        (ast::Value::Bit(b), ColumnType::VarBit(max)) => Ok(ast::Value::Bit(crate::bit::truncate(
            b,
            max.map(|n| n as usize),
        ))),
        (ast::Value::Bit(b), ColumnType::Text) => Ok(ast::Value::Text(crate::bit::format(b))),
        // INT ↔ BIT: `int::bit(n)` takes the low `n` bits of the 32-bit two's-complement value
        // (most-significant first); `bit::int` right-aligns the bits in a 32-bit field and reads
        // them as a signed 32-bit integer. A bit string wider than 32 bits overflows loudly.
        (ast::Value::Int(i), ColumnType::Bit(n)) => {
            Ok(ast::Value::Bit(crate::bit::from_int(*i, n as usize)))
        },
        (ast::Value::Bit(b), ColumnType::Int) => crate::bit::to_int(b)
            .map(ast::Value::Int)
            .ok_or(Error::IntegerOutOfRange),
        // Render temporal + UUID back to their canonical text form.
        (ast::Value::Date(d), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::temporal::format_date(*d)))
        },
        (ast::Value::Time(t), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::temporal::format_time(*t)))
        },
        (ast::Value::TimeTz(t), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::temporal::format_timetz(*t)))
        },
        (ast::Value::Timestamp(t), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::temporal::format_timestamp(*t)))
        },
        (ast::Value::TimestampTz(t), ColumnType::Text) => Ok(ast::Value::Text(
            crate::temporal::format_timestamptz_at(*t, super::statement_tz_offset_secs()),
        )),
        (ast::Value::Uuid(u), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::temporal::format_uuid(u)))
        },
        (ast::Value::Macaddr(m), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::macaddr::format(*m)))
        },
        (ast::Value::Macaddr8(m), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::macaddr8::format(*m)))
        },
        // GEOMETRY → Text renders the canonical text form.
        (ast::Value::Geometry(g), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::geometry::format(g)))
        },
        // Temporal narrowing/widening: a TIMESTAMP[TZ] splits into its DATE
        // (floor of whole days since the epoch) and TIME-of-day (micros within the day); a DATE
        // widens to midnight. `div_euclid`/`rem_euclid` floor toward negative infinity so dates
        // before the epoch land on the correct day with a non-negative time-of-day.
        // TIMESTAMP ↔ TIMESTAMPTZ move through the session-local wall clock: an instant becomes
        // the wall time the session zone shows for it, and a wall time is read as being in the
        // session zone. Under the default UTC both are the identity.
        (ast::Value::TimestampTz(t), ColumnType::Timestamp) => t
            .checked_add(session_zone_micros())
            .map(ast::Value::Timestamp)
            .ok_or_else(timestamp_overflow),
        (ast::Value::Timestamp(t), ColumnType::TimestampTz) => t
            .checked_sub(session_zone_micros())
            .map(ast::Value::TimestampTz)
            .ok_or_else(timestamp_overflow),
        (ast::Value::Timestamp(t), ColumnType::Date) => i32::try_from(t.div_euclid(MICROS_PER_DAY))
            .map(ast::Value::Date)
            .map_err(|_| invalid_cast(&t.to_string(), ColumnType::Date)),
        // An instant's date / time-of-day are its session-local wall-clock fields.
        (ast::Value::TimestampTz(t), ColumnType::Date) => {
            let wall = t
                .checked_add(session_zone_micros())
                .ok_or_else(timestamp_overflow)?;
            i32::try_from(wall.div_euclid(MICROS_PER_DAY))
                .map(ast::Value::Date)
                .map_err(|_| invalid_cast(&wall.to_string(), ColumnType::Date))
        },
        (ast::Value::Timestamp(t), ColumnType::Time) => {
            Ok(ast::Value::Time(t.rem_euclid(MICROS_PER_DAY)))
        },
        (ast::Value::TimestampTz(t), ColumnType::Time) => t
            .checked_add(session_zone_micros())
            .map(|wall| ast::Value::Time(wall.rem_euclid(MICROS_PER_DAY)))
            .ok_or_else(timestamp_overflow),
        // A time with a zone keeps its local time without it; a time without one, or a timestamp
        // with one, takes the session's zone.
        (ast::Value::TimeTz(packed), ColumnType::Time) => Ok(ast::Value::Time(
            crate::temporal::timetz_local_micros(*packed).rem_euclid(MICROS_PER_DAY),
        )),
        (ast::Value::Time(t), ColumnType::TimeTz) => Ok(ast::Value::TimeTz(
            crate::temporal::pack_timetz(*t, super::statement_tz_offset_secs()),
        )),
        (ast::Value::TimestampTz(t), ColumnType::TimeTz) => t
            .checked_add(session_zone_micros())
            .map(|wall| {
                ast::Value::TimeTz(crate::temporal::pack_timetz(
                    wall.rem_euclid(MICROS_PER_DAY),
                    super::statement_tz_offset_secs(),
                ))
            })
            .ok_or_else(timestamp_overflow),
        // An interval's time part, within one day, is a time of day; a time is the interval since
        // midnight.
        (ast::Value::Interval(iv), ColumnType::Time) => {
            Ok(ast::Value::Time(iv.micros.rem_euclid(MICROS_PER_DAY)))
        },
        (ast::Value::Time(t), ColumnType::Interval) => {
            Ok(ast::Value::Interval(crate::interval::Interval {
                months: 0,
                days: 0,
                micros: *t,
            }))
        },
        (ast::Value::Date(d), ColumnType::Timestamp) => i64::from(*d)
            .checked_mul(MICROS_PER_DAY)
            .map(ast::Value::Timestamp)
            .ok_or_else(|| invalid_cast(&crate::temporal::format_date(*d), ColumnType::Timestamp)),
        (ast::Value::Date(d), ColumnType::TimestampTz) => i64::from(*d)
            .checked_mul(MICROS_PER_DAY)
            .and_then(|midnight| midnight.checked_sub(session_zone_micros()))
            .map(ast::Value::TimestampTz)
            .ok_or_else(|| {
                invalid_cast(&crate::temporal::format_date(*d), ColumnType::TimestampTz)
            }),
        // NUMERIC: cast into NUMERIC (rescaling to the target scale when constrained), and
        // out of NUMERIC to Int / Float / Text.
        (ast::Value::Numeric(d), ColumnType::Numeric { precision, scale }) => {
            Ok(ast::Value::Numeric(cast_to_numeric(*d, precision, scale)?))
        },
        (ast::Value::Int(i), ColumnType::Numeric { precision, scale }) => Ok(ast::Value::Numeric(
            cast_to_numeric(crate::numeric::Decimal::from_i64(*i), precision, scale)?,
        )),
        (ast::Value::Float(f), ColumnType::Numeric { precision, scale }) => {
            let d = crate::numeric::from_f64_input(*f)
                .map_err(|e| Error::numeric_input(e, precision, scale, &f.to_string()))?;
            Ok(ast::Value::Numeric(cast_to_numeric(d, precision, scale)?))
        },
        (ast::Value::Text(s), ColumnType::Numeric { precision, scale }) => {
            let d = crate::numeric::parse_input(s)
                .map_err(|e| Error::numeric_input(e, precision, scale, s))?;
            Ok(ast::Value::Numeric(cast_to_numeric(d, precision, scale)?))
        },
        // SQL `CAST(numeric AS integer)` rounds half-away-from-zero (`2.6 -> 3`, `-2.5 -> -3`),
        // matching the float -> int cast above, not truncation toward zero.
        (ast::Value::Numeric(d), ColumnType::Int) => d
            .to_i64_rounded()
            .map(ast::Value::Int)
            .ok_or_else(|| invalid_cast(&d.format(), ColumnType::Int)),
        (ast::Value::Numeric(d), ColumnType::Float) => Ok(ast::Value::Float(d.to_f64())),
        (ast::Value::Numeric(d), ColumnType::Text) => Ok(ast::Value::Text(d.format())),
        // JSON: text -> json (parse + canonicalize), json -> text (canonical).
        (ast::Value::Text(s), ColumnType::Json) => {
            let _tree = hold_tree(crate::json::tree_size(s))?;
            crate::json::canonicalize(s)
                .map(ast::Value::Json)
                .ok_or_else(|| invalid_cast(s, ColumnType::Json))
        },
        // `json::text` renders the spaced display form (`{"a": 1}`), like the standard jsonb output.
        (ast::Value::Json(s), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::json::display_form(s)))
        },
        // FULL-TEXT: text -> tsvector/tsquery parses + canonicalizes the *literal* (no tokenizing or
        // stemming — that is `to_tsvector`/`to_tsquery`); the native value -> text is its canonical
        // form. A malformed literal is a loud syntax error from the parser.
        (ast::Value::Text(s), ColumnType::Tsvector) => {
            Ok(ast::Value::Tsvector(crate::fts::parse_tsvector(s)?))
        },
        (ast::Value::Text(s), ColumnType::Tsquery) => {
            Ok(ast::Value::Tsquery(crate::fts::parse_tsquery(s)?))
        },
        // XML: text -> xml validates as well-formed content (the CONTENT mode of the cast) and keeps
        // the text verbatim; a malformed value is a loud error. xml -> text is that stored text.
        (ast::Value::Text(s), ColumnType::Xml) => {
            crate::xml::validate(s, crate::xml::XmlMode::Content).map_err(|why| Error::Coded {
                message: format!("invalid XML content: {why}"),
                sqlstate: "2200N", // invalid_xml_content
            })?;
            Ok(ast::Value::Xml(s.clone()))
        },
        (ast::Value::Xml(s), ColumnType::Text) => Ok(ast::Value::Text(s.clone())),
        // tsvector/tsquery -> text is the stored canonical text (identity casts handled above).
        (ast::Value::Tsvector(s) | ast::Value::Tsquery(s), ColumnType::Text) => {
            Ok(ast::Value::Text(s.clone()))
        },
        // INTERVAL: text -> interval (parse), interval -> text (canonical form).
        (ast::Value::Text(s), ColumnType::Interval) => crate::interval::Interval::parse(s)
            .map(ast::Value::Interval)
            .ok_or_else(|| invalid_cast(s, ColumnType::Interval)),
        (ast::Value::Interval(iv), ColumnType::Text) => Ok(ast::Value::Text(iv.format())),
        // ARRAY: array -> text (`{...}` form); identity handled above.
        (ast::Value::Array(items), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::display::array_text(items)))
        },
        // text `{...}` -> array: parse, then cast each element to the array's element type.
        (ast::Value::Text(s), ColumnType::Array(elem)) => Ok(ast::Value::Array(parse_text_array(
            s,
            element_cast_type(elem),
        )?)),
        // VECTOR: `'[..]'::VECTOR(n)` text→vector with a dimension check; identity;
        // vector→text renders the `[..]` form.
        (ast::Value::Vector(v), ColumnType::Vector(dim)) => {
            check_vector_dim(v.len(), dim)?;
            Ok(value)
        },
        (ast::Value::Text(s), ColumnType::Vector(dim)) => {
            let v = crate::vector::parse(s).ok_or_else(|| invalid_cast(s, target))?;
            if v.is_empty() {
                return Err(super::row::empty_vector());
            }
            check_vector_dim(v.len(), dim).map(|()| ast::Value::Vector(v))
        },
        (ast::Value::Vector(v), ColumnType::Text) => Ok(ast::Value::Text(crate::vector::format(v))),
        // BYTEA input: `\x<hex>` is the hex form; anything else is the escape form (each character
        // is its own bytes, `\\` is a literal backslash, `\ooo` an octal byte) — so `'abc'::BYTEA`
        // is the three bytes `abc`, matching the standard bytea text input. Bytes → `\x<hex>` text.
        (ast::Value::Text(s), ColumnType::Bytes) => {
            let bytes = if s.starts_with("\\x") {
                parse_bytea(s).ok_or_else(|| invalid_cast(s, target))?
            } else {
                decode_bytea(s, "escape")?
            };
            Ok(ast::Value::Bytes(bytes))
        },
        (ast::Value::Bytes(b), ColumnType::Text) => {
            Ok(ast::Value::Text(crate::display::bytea_hex(b)))
        },
        // JSON scalar casts: a bare JSON number or boolean re-parses
        // through the ordinary text cast to the numeric/bool target — `('[1,2]'::jsonb->0)::int`.
        // Objects, arrays, quoted strings, and json `null` are refused loudly (as the reference
        // does: a jsonb string does not cast to a number).
        (
            ast::Value::Json(j),
            ColumnType::Int
            | ColumnType::SmallInt
            | ColumnType::BigInt
            | ColumnType::Float
            | ColumnType::Real
            | ColumnType::Numeric { .. }
            | ColumnType::Bool,
        ) => {
            let t = j.trim();
            if t.is_empty() || t == "null" || t.starts_with(['{', '[', '"']) {
                return Err(invalid_cast(j, target));
            }
            cast_value(ast::Value::Text(t.to_owned()), target)
        },
        // A number or boolean casts to the JSON scalar it spells (`1::jsonb` is `1`,
        // `true::jsonb` is `true`), the same scalar `to_json` builds. A non-finite float becomes
        // the JSON string `"NaN"` / `"Infinity"`, as JSON has no number for it.
        (
            ast::Value::Int(_)
            | ast::Value::Float(_)
            | ast::Value::Numeric(_)
            | ast::Value::Bool(_),
            ColumnType::Json,
        ) => Ok(ast::Value::Json(crate::json::to_text(
            &crate::json::value_to_json(&value),
        ))),
        _ => Err(Error::CannotCoerce(format!(
            "cannot cast from {:?} to {:?}",
            runtime_type(&value),
            target,
        ))),
    }?;
    // A narrowing integer cast (`::int`/`::int4`/`::smallint`/`::int2`) errors when the value overflows
    // the target width, like the reference engine (`9999999999::int`) and the storage-side int range check.
    // BIGINT and non-integer targets impose no extra bound.
    if let ast::Value::Int(i) = result
        && int_value_bounds(declared).is_some_and(|(lo, hi)| i < lo || i > hi)
    {
        if declared == ColumnType::SmallInt {
            return Err(Error::Coded {
                message: "smallint out of range".to_owned(),
                sqlstate: "22003",
            });
        }
        return Err(Error::IntegerOutOfRange);
    }
    Ok(result)
}

/// The type an element of an array of `elem` is read as. An integer array keeps 64-bit elements,
/// so its elements read as `BIGINT`; an array declared with a narrower element brings them to it
/// separately ([`super::row::fit_array_elements`]).
pub(super) const fn element_cast_type(elem: nusadb_core::engine::ArrayElem) -> ColumnType {
    match elem {
        nusadb_core::engine::ArrayElem::Int => ColumnType::BigInt,
        other => other.column_type(),
    }
}

/// Parse a `{...}` array text literal and cast each element to `elem_ty`. Shared
/// by `CAST(... AS T[])` and the row encoder's text→array coercion (one parse+cast path).
pub(super) fn parse_text_array(s: &str, elem_ty: ColumnType) -> Result<Vec<ast::Value>, Error> {
    use crate::executor::row::{ArrayTextError, parse_array_text_checked};
    let tokens = match parse_array_text_checked(s) {
        Ok(tokens) => tokens,
        Err(ArrayTextError::TooDeep(dims)) => {
            return Err(crate::executor::row::array_dims_exceeded(dims));
        },
        Err(ArrayTextError::Malformed) => {
            return Err(invalid_cast(
                s,
                ColumnType::Array(elem_array_marker(elem_ty)),
            ));
        },
    };
    // A ragged multidimensional text form is malformed, like the reference engine. The check
    // recurses through every level itself, so one call covers the whole value.
    check_rectangular_array(&tokens)?;
    cast_array_tokens(tokens, elem_ty)
}

/// Cast parsed array tokens to the element type, recursing into nested sub-arrays (a
/// multidimensional value casts each leaf, not the sub-array itself). The caller has already
/// checked the value is rectangular; its depth is bounded by wherever it was built (constructor,
/// text parser or tuple decoder), so this recursion is bounded too.
fn cast_array_tokens(
    tokens: Vec<ast::Value>,
    elem_ty: ColumnType,
) -> Result<Vec<ast::Value>, Error> {
    tokens
        .into_iter()
        .map(|tok| match tok {
            ast::Value::Array(sub) => Ok(ast::Value::Array(cast_array_tokens(sub, elem_ty)?)),
            other => cast_value(other, elem_ty),
        })
        .collect()
}

/// Best-effort element marker for an array error message; defaults to `Int` for non-scalar.
fn elem_array_marker(elem_ty: ColumnType) -> nusadb_core::engine::ArrayElem {
    nusadb_core::engine::ArrayElem::from_column_type(elem_ty)
        .unwrap_or(nusadb_core::engine::ArrayElem::Int)
}

/// Reject a vector whose component count does not match the column's declared `VECTOR(dim)`.
fn check_vector_dim(got: usize, dim: u32) -> Result<(), Error> {
    // `dim == 0` is the dimensionless-cast infer sentinel (`'[..]'::vector`): any length is accepted,
    // the value keeping its own dimension. A declared VECTOR column always carries a positive `dim`.
    if dim == 0 || got as u64 == u64::from(dim) {
        Ok(())
    } else {
        Err(super::row::vector_dimension_mismatch(dim, got))
    }
}

/// Build the error for a text value that does not parse as `target` (a temporal, UUID, numeric,
/// integer, float, or boolean cast) — an invalid-representation data exception.
fn invalid_cast(s: &str, target: ColumnType) -> Error {
    Error::InvalidValue {
        ty: target,
        value: s.to_owned(),
    }
}

/// Parse a `text -> DATE`, distinguishing (like the reference engine) a mis-shaped literal — an
/// `invalid_datetime_format` error (`22007`) — from a well-shaped but out-of-range one such as
/// `2023-02-30`, which is a `datetime_field_overflow` (`22008`).
pub(super) fn date_from_text(s: &str) -> Result<i32, Error> {
    crate::temporal::parse_date_input(s).ok_or_else(|| {
        if crate::temporal::is_date_field_out_of_range(s) {
            Error::DatetimeOverflow(format!("date/time field value out of range: \"{s}\""))
        } else {
            invalid_cast(s, ColumnType::Date)
        }
    })
}

/// Rescale a decimal to a NUMERIC cast target: to the declared `scale` when constrained
/// (`precision > 0`, also enforcing the precision), otherwise unchanged.
fn cast_to_numeric(
    d: crate::numeric::Decimal,
    precision: u8,
    scale: u8,
) -> Result<crate::numeric::Decimal, Error> {
    if d.is_nan() {
        return Ok(d); // a NaN carries no precision/scale and fits any NUMERIC(p, s)
    }
    if precision == 0 {
        return Ok(d);
    }
    // A value that parses but does not fit the declared precision/scale is *out of range*, not an
    // invalid representation — the standard numeric-range code, matching arithmetic overflow.
    let overflow = || Error::numeric_field_overflow(precision, scale);
    let rescaled = d.rescale(scale).ok_or_else(overflow)?;
    if rescaled.required_precision() > u32::from(precision) {
        return Err(overflow());
    }
    Ok(rescaled)
}

/// `ENCODE(bytea, format)` — render raw bytes as text in the `hex` (lowercase, no `\x` prefix) or
/// `escape` (NUL and high-bit bytes as `\nnn` octal, backslash doubled, everything else raw)
/// format. Accept only the `UTF8` encoding (the engine's native text encoding) for `convert_to`/
/// `convert_from`. `UTF8` and `UTF-8` are the same encoding; any other is rejected loudly rather
/// than silently mis-transcoded.
fn require_utf8_encoding(encoding: &str) -> Result<(), Error> {
    let normalized = encoding.trim().to_ascii_uppercase().replace('-', "");
    if normalized == "UTF8" {
        Ok(())
    } else {
        Err(Error::Unsupported(format!(
            "convert: only the UTF8 encoding is supported, got `{encoding}`"
        )))
    }
}

fn encode_bytea(bytes: &[u8], format: &str) -> Result<String, Error> {
    match format.to_ascii_lowercase().as_str() {
        "hex" => {
            let mut out = String::with_capacity(bytes.len() * 2);
            for b in bytes {
                out.push(char::from_digit(u32::from(b >> 4), 16).unwrap_or('0'));
                out.push(char::from_digit(u32::from(b & 0x0f), 16).unwrap_or('0'));
            }
            Ok(out)
        },
        "escape" => {
            // The reference engine's `escape` form emits only a NUL byte (`\000`) and any high-bit
            // byte (`0x80..=0xff`, as a 3-digit octal `\nnn`) as escapes, and doubles a backslash
            // (`\\`); every other byte (0x01..=0x7f, including control characters like tab/newline) is
            // emitted raw.
            let mut out = String::with_capacity(bytes.len());
            for &b in bytes {
                match b {
                    b'\\' => out.push_str("\\\\"),
                    0x00 | 0x80..=0xff => {
                        out.push('\\');
                        out.push(char::from_digit(u32::from(b >> 6) & 0x7, 8).unwrap_or('0'));
                        out.push(char::from_digit(u32::from(b >> 3) & 0x7, 8).unwrap_or('0'));
                        out.push(char::from_digit(u32::from(b) & 0x7, 8).unwrap_or('0'));
                    },
                    _ => out.push(b as char),
                }
            }
            Ok(out)
        },
        "base64" => Ok(base64_encode(bytes)),
        other => Err(Error::InvalidParameterValue(format!(
            "ENCODE format {other:?} (supported: hex, escape, base64)"
        ))),
    }
}

/// The standard base-64 alphabet (RFC 4648 §4): `A-Z`, `a-z`, `0-9`, `+`, `/`, with `=` padding.
const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode raw bytes as standard base-64 text (RFC 4648, with `=` padding) — the `base64` form of
/// `ENCODE`. Each 3-byte group becomes 4 output characters; a 1- or 2-byte tail is padded.
/// The reference engine wraps the output into lines of at most 76 characters, emitting a newline
/// after every 76th output character (so a total that is an exact multiple of 76 ends with a
/// trailing newline). `DECODE(..., 'base64')` ignores the embedded newlines, so the round-trip is
/// preserved.
fn base64_encode(bytes: &[u8]) -> String {
    // Map a 6-bit group to its alphabet symbol. The `& 0x3f` keeps the index in `0..64`, so the
    // lookup always hits; the `unwrap_or` is unreachable and only satisfies the no-indexing lint.
    let sym = |six: u32| {
        BASE64_ALPHABET
            .get(six as usize & 0x3f)
            .copied()
            .unwrap_or(b'A') as char
    };
    let encoded = bytes.len().div_ceil(3) * 4;
    // One newline per completed 76-character line.
    let mut out = String::with_capacity(encoded + encoded / 76 + 1);
    let mut line_len: usize = 0;
    let mut emit = |out: &mut String, ch: char| {
        out.push(ch);
        line_len += 1;
        if line_len == 76 {
            out.push('\n');
            line_len = 0;
        }
    };
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk.first().copied().unwrap_or(0));
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let n = (b0 << 16) | (b1 << 8) | b2;
        emit(&mut out, sym(n >> 18));
        emit(&mut out, sym(n >> 12));
        emit(&mut out, if chunk.len() > 1 { sym(n >> 6) } else { '=' });
        emit(&mut out, if chunk.len() > 2 { sym(n) } else { '=' });
    }
    out
}

/// Decode standard base-64 text (RFC 4648) into raw bytes, the `base64` form of `DECODE`.
/// ASCII whitespace between characters is ignored; any other non-alphabet byte is an error.
fn base64_decode(text: &str) -> Result<Vec<u8>, Error> {
    /// Map an alphabet byte to its 6-bit value, or `None` for a non-alphabet byte.
    fn sextet(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut acc: u32 = 0;
    let mut bits = 0_u32;
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    for &b in text.as_bytes() {
        if b == b'=' || b.is_ascii_whitespace() {
            continue;
        }
        let v = sextet(b).ok_or_else(|| {
            Error::InvalidParameterValue(format!(
                "DECODE base64: invalid character {:?}",
                b as char
            ))
        })?;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            // The mask constrains the value to `0..256`, so `try_from` never fails.
            out.push(u8::try_from((acc >> bits) & 0xff).unwrap_or(0));
        }
    }
    Ok(out)
}

/// `DECODE(text, format)` — parse text in the `hex` or `escape` format into raw bytes; the inverse of
/// [`encode_bytea`].
fn decode_bytea(s: &str, format: &str) -> Result<Vec<u8>, Error> {
    match format.to_ascii_lowercase().as_str() {
        "hex" => {
            let hex: String = s.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            if !hex.len().is_multiple_of(2) {
                return Err(Error::InvalidParameterValue(
                    "DECODE hex: odd number of digits".to_owned(),
                ));
            }
            let mut out = Vec::with_capacity(hex.len() / 2);
            let mut chars = hex.chars();
            while let (Some(a), Some(b)) = (chars.next(), chars.next()) {
                let hi = a.to_digit(16).ok_or_else(|| {
                    Error::InvalidParameterValue("DECODE hex: invalid digit".to_owned())
                })?;
                let lo = b.to_digit(16).ok_or_else(|| {
                    Error::InvalidParameterValue("DECODE hex: invalid digit".to_owned())
                })?;
                out.push(u8::try_from(hi * 16 + lo).unwrap_or(0));
            }
            Ok(out)
        },
        "escape" => {
            let mut out = Vec::with_capacity(s.len());
            let mut chars = s.chars().peekable();
            while let Some(c) = chars.next() {
                if c != '\\' {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                    continue;
                }
                match chars.peek() {
                    Some('\\') => {
                        chars.next();
                        out.push(b'\\');
                    },
                    Some(d) if d.is_digit(8) => {
                        let mut val = 0u32;
                        for _ in 0..3 {
                            match chars.peek().and_then(|c| c.to_digit(8)) {
                                Some(d) => {
                                    val = val * 8 + d;
                                    chars.next();
                                },
                                None => break,
                            }
                        }
                        out.push(u8::try_from(val).map_err(|_| {
                            Error::InvalidParameterValue(
                                "DECODE escape: octal value out of range".to_owned(),
                            )
                        })?);
                    },
                    _ => out.push(b'\\'),
                }
            }
            Ok(out)
        },
        "base64" => base64_decode(s),
        other => Err(Error::InvalidParameterValue(format!(
            "DECODE format {other:?} (supported: hex, escape, base64)"
        ))),
    }
}

/// Parse a `BYTEA` text value in the standard `\x<hex>` input form into raw bytes. Returns
/// `None` for a missing `\x` prefix, an odd hex length, or a non-hex digit. The inverse of
/// [`crate::display::bytea_hex`].
pub(crate) fn parse_bytea(s: &str) -> Option<Vec<u8>> {
    let hex = s.strip_prefix("\\x")?;
    if hex.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let mut chars = hex.chars();
    while let (Some(a), Some(b)) = (chars.next(), chars.next()) {
        let hi = a.to_digit(16)?;
        let lo = b.to_digit(16)?;
        out.push(u8::try_from(hi * 16 + lo).ok()?);
    }
    Some(out)
}

fn runtime_type(v: &ast::Value) -> ColumnType {
    match v {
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
        ast::Value::Array(items) => ColumnType::Array(crate::executor::row::array_elem_of(items)),
        #[allow(
            clippy::cast_possible_truncation,
            reason = "vector dim fits u32 by construction"
        )]
        ast::Value::Vector(v) => ColumnType::Vector(v.len() as u32),
        ast::Value::Bytes(_) => ColumnType::Bytes,
    }
}

/// Evaluate a `CASE` expression. Simple form: compare `operand` against each
/// branch's `when`; first equal wins. Searched form: first `when` that
/// evaluates to `Bool(true)` wins. No match + no `ELSE` → `NULL`.
fn eval_case(
    operand: Option<&TypedExpr>,
    branches: &[TypedCaseBranch],
    default: Option<&TypedExpr>,
    row: &Row,
) -> Result<ast::Value, Error> {
    let operand_value = match operand {
        Some(expr) => Some(eval(expr, row)?),
        None => None,
    };
    for branch in branches {
        let when_value = eval(&branch.when, row)?;
        let matched = operand_value.as_ref().map_or_else(
            // Searched form: only literal Bool(true) qualifies; NULL is "no".
            || matches!(when_value, ast::Value::Bool(true)),
            // Simple form: NULL on either side is "no match" (SQL semantics).
            |op| {
                !matches!(op, ast::Value::Null)
                    && !matches!(when_value, ast::Value::Null)
                    && compare(op, &when_value) == Ordering::Equal
            },
        );
        if matched {
            return eval(&branch.then, row);
        }
    }
    default.map_or(Ok(ast::Value::Null), |expr| eval(expr, row))
}

/// `expr LIKE pattern`: `NULL` in either operand → `NULL`. Otherwise match
/// `%` (any run of chars) and `_` (one char) literally. `negated` flips the
/// result for `NOT LIKE`.
fn eval_like(
    expr: &TypedExpr,
    pattern: &TypedExpr,
    negated: bool,
    escape: Option<char>,
    case_insensitive: bool,
    row: &Row,
) -> Result<ast::Value, Error> {
    let subject = eval(expr, row)?;
    let pat = eval(pattern, row)?;
    if matches!(subject, ast::Value::Null) || matches!(pat, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    let (ast::Value::Text(subject_s), ast::Value::Text(pat_s)) = (&subject, &pat) else {
        // Type-incompatible post-analyzer — defensive fallback.
        return Ok(ast::Value::Null);
    };
    let matched = like_match(subject_s, pat_s, escape, case_insensitive);
    Ok(ast::Value::Bool(matched ^ negated))
}

/// Evaluate `subject ~ pattern` / `~*` / `!~` / `!~*`: `NULL` in either operand → `NULL`.
/// The pattern is compiled with the `i` flag for the case-insensitive forms; an invalid pattern
/// surfaces as [`Error::InvalidRegex`]. The match result is flipped for the negated forms.
fn eval_regex_match(
    expr: &TypedExpr,
    pattern: &TypedExpr,
    case_sensitive: bool,
    negated: bool,
    row: &Row,
) -> Result<ast::Value, Error> {
    let subject = eval(expr, row)?;
    let pat = eval(pattern, row)?;
    if matches!(subject, ast::Value::Null) || matches!(pat, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    let (ast::Value::Text(subject_s), ast::Value::Text(pat_s)) = (&subject, &pat) else {
        // Type-incompatible post-analyzer — defensive fallback.
        return Ok(ast::Value::Null);
    };
    let flags = if case_sensitive { "" } else { "i" };
    let (re, _) = compile_regex(pat_s, flags)?;
    Ok(ast::Value::Bool(re.is_match(subject_s) ^ negated))
}

/// Evaluate `expr [NOT] SIMILAR TO pattern`. `NULL` on either side yields `NULL`. The SQL
/// `SIMILAR TO` pattern is translated to an anchored POSIX regex (see [`similar_to_regex`]) and
/// matched against the whole subject; `negated` flips the result.
fn eval_similar_to(
    expr: &TypedExpr,
    pattern: &TypedExpr,
    negated: bool,
    row: &Row,
) -> Result<ast::Value, Error> {
    let subject = eval(expr, row)?;
    let pat = eval(pattern, row)?;
    if matches!(subject, ast::Value::Null) || matches!(pat, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    let (ast::Value::Text(subject_s), ast::Value::Text(pat_s)) = (&subject, &pat) else {
        // Type-incompatible post-analyzer — defensive fallback.
        return Ok(ast::Value::Null);
    };
    let (re, _) = compile_regex(&similar_to_regex(pat_s), "")?;
    Ok(ast::Value::Bool(re.is_match(subject_s) ^ negated))
}

/// Translate a SQL `SIMILAR TO` pattern into an **anchored** POSIX regex (`^(?:…)$`), so a match
/// covers the whole subject. `_`→`.` and `%`→`.*`; the regex metacharacters
/// `| * + ? ( ) { }` pass through with their regex meaning; a `[ … ]` bracket expression is copied
/// verbatim; the default escape character `\` makes the next character a literal; every other
/// character is emitted as a regex literal (so `.`, `^`, `$`, etc. match themselves).
fn similar_to_regex(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 6);
    out.push_str("^(?:");
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            // Escape: the next character is taken literally (default escape `\`).
            '\\' => match chars.next() {
                Some(next) => out.push_str(&regex::escape(&next.to_string())),
                None => out.push_str("\\\\"),
            },
            '%' => out.push_str(".*"),
            '_' => out.push('.'),
            // SIMILAR-TO operators that map 1:1 onto regex syntax.
            '|' | '*' | '+' | '?' | '(' | ')' | '{' | '}' => out.push(c),
            // Bracket expression: copy through the closing `]` (regex char-class syntax matches).
            '[' => {
                out.push('[');
                for b in chars.by_ref() {
                    out.push(b);
                    if b == ']' {
                        break;
                    }
                }
            },
            // Any other character is a literal (escape it if the regex engine treats it specially).
            other => out.push_str(&regex::escape(&other.to_string())),
        }
    }
    out.push_str(")$");
    out
}

/// Two-pointer pattern matcher: `%` matches zero or more chars, `_` matches
/// exactly one char, every other character is literal. `O(n·m)` worst case,
/// linear on typical patterns.
///
/// `escape` is the `ESCAPE 'c'` character: in the pattern, `c` makes the next character a
/// literal (so `c%`, `c_`, `cc` match a literal `%`/`_`/`c`); a trailing `c` is itself a literal.
/// `None` (no `ESCAPE` clause) means no escaping — `%`/`_` are always wildcards.
///
/// Bounded-index discipline: every `pat[..]` / `text[..]` access is gated behind a `pi < pat.len()`
/// or `ti < text.len()` test in the same condition, so the indexing is provably in range —
/// `clippy::indexing_slicing` is muted with that justification.
#[allow(
    clippy::indexing_slicing,
    reason = "every index access is guarded by an explicit length check in the same condition"
)]
fn like_match(subject: &str, pattern: &str, escape: Option<char>, case_insensitive: bool) -> bool {
    let text: Vec<char> = subject.chars().collect();
    // Expand the pattern into `(char, is_literal)`: an escaped character is forced literal so it is
    // matched verbatim rather than as a `%`/`_` wildcard. With `escape == None` nothing is escaped,
    // reproducing the original wildcard-only behavior exactly.
    let raw: Vec<char> = pattern.chars().collect();
    let mut pat: Vec<(char, bool)> = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if Some(raw[i]) == escape && i + 1 < raw.len() {
            pat.push((raw[i + 1], true));
            i += 2;
        } else {
            // A non-escape char, or a trailing escape char with nothing to escape: a literal.
            pat.push((raw[i], false));
            i += 1;
        }
    }
    let is_wild = |c: (char, bool), w: char| c == (w, false);
    // For `ILIKE`, a literal pattern character matches a source character case-insensitively. This is
    // folded per character (not by lower-casing the whole strings), so a `_` still matches exactly one
    // source character even when a letter's lowercase form has a different length, and the `ESCAPE`
    // character keeps its case.
    let char_eq =
        |p: char, s: char| p == s || (case_insensitive && p.to_lowercase().eq(s.to_lowercase()));
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_text, mut star_pat): (Option<usize>, Option<usize>) = (None, None);

    while ti < text.len() {
        if pi < pat.len() && is_wild(pat[pi], '%') {
            star_text = Some(ti);
            star_pat = Some(pi);
            pi += 1;
        } else if pi < pat.len() && (is_wild(pat[pi], '_') || char_eq(pat[pi].0, text[ti])) {
            ti += 1;
            pi += 1;
        } else if let (Some(s_ti), Some(s_pi)) = (star_text, star_pat) {
            ti = s_ti + 1;
            star_text = Some(s_ti + 1);
            pi = s_pi + 1;
        } else {
            return false;
        }
    }
    while pi < pat.len() && is_wild(pat[pi], '%') {
        pi += 1;
    }
    pi == pat.len()
}

/// Three-valued IN: TRUE if any item equals; FALSE if no items equal and no
/// NULL items; otherwise NULL. `negated` flips TRUE↔FALSE (NOT IN).
///
/// An empty list (a subquery that returned no rows) holds no value, so nothing is a member of it,
/// a `NULL` included: IN is FALSE and NOT IN is TRUE, and the probe is not evaluated.
fn eval_in_list(
    expr: &TypedExpr,
    list: &[TypedExpr],
    negated: bool,
    set: Option<&super::in_set::ConstSet>,
    row: &Row,
) -> Result<ast::Value, Error> {
    if list.is_empty() {
        return Ok(ast::Value::Bool(negated));
    }
    let target = eval(expr, row)?;
    if matches!(target, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    // A list of constants held as a set answers with one lookup, exactly as the comparisons below
    // would; a value of another kind than its members is compared with each of them.
    if let Some(found) = set.and_then(|set| set.contains(&target).map(|f| (f, set.has_null()))) {
        return Ok(match found {
            (true, _) => ast::Value::Bool(!negated),
            (false, true) => ast::Value::Null,
            (false, false) => ast::Value::Bool(negated),
        });
    }
    let mut saw_null = false;
    for item in list {
        let candidate = eval(item, row)?;
        if matches!(candidate, ast::Value::Null) {
            saw_null = true;
            continue;
        }
        if compare(&target, &candidate) == Ordering::Equal {
            return Ok(ast::Value::Bool(!negated));
        }
    }
    if saw_null {
        Ok(ast::Value::Null)
    } else {
        Ok(ast::Value::Bool(negated))
    }
}

/// `expr BETWEEN low AND high` ≡ `low <= expr AND expr <= high`. NULL in any
/// operand → NULL. `negated` flips the final boolean.
fn eval_between(
    expr: &TypedExpr,
    low: &TypedExpr,
    high: &TypedExpr,
    negated: bool,
    symmetric: bool,
    row: &Row,
) -> Result<ast::Value, Error> {
    let v = eval(expr, row)?;
    let l = eval(low, row)?;
    let h = eval(high, row)?;
    if matches!(v, ast::Value::Null)
        || matches!(l, ast::Value::Null)
        || matches!(h, ast::Value::Null)
    {
        return Ok(ast::Value::Null);
    }
    // `SYMMETRIC` makes the bounds order-insensitive: test against `[LEAST(l,h), GREATEST(l,h)]`.
    // Each bound is still evaluated exactly once (above), so a volatile bound is not re-run.
    let (l, h) = if symmetric && matches!(compare(&l, &h), Ordering::Greater) {
        (h, l)
    } else {
        (l, h)
    };
    let in_range =
        !matches!(compare(&v, &l), Ordering::Less) && !matches!(compare(&v, &h), Ordering::Greater);
    Ok(ast::Value::Bool(in_range ^ negated))
}

/// `(s1, e1) OVERLAPS (s2, e2)` — do two time periods overlap?
///
/// Each end may be a temporal value or an `INTERVAL`; in the interval form the real end is
/// `start + interval`. Each pair is then normalized to `(start, end)` and the overlap decided under
/// three-valued (Kleene) logic, so a `NULL` endpoint yields `UNKNOWN` (a `NULL` boolean) rather than
/// collapsing to `false`. Validated against the reference engine's exact truth table.
fn eval_overlaps(
    s1: &TypedExpr,
    e1: &TypedExpr,
    s2: &TypedExpr,
    e2: &TypedExpr,
    row: &Row,
) -> Result<ast::Value, Error> {
    let (start1, end1) = overlaps_endpoints(s1, e1, row)?;
    let (start2, end2) = overlaps_endpoints(s2, e2, row)?;
    let (start1, end1) = normalize_period(start1, end1);
    let (start2, end2) = normalize_period(start2, end2);

    // Three-valued comparisons on temporal endpoints: `None` (UNKNOWN) whenever an operand is NULL.
    let gt = |a: &ast::Value, b: &ast::Value| overlaps_cmp(a, b).map(Ordering::is_gt);
    let ge = |a: &ast::Value, b: &ast::Value| overlaps_cmp(a, b).map(Ordering::is_ge);
    let eq = |a: &ast::Value, b: &ast::Value| overlaps_cmp(a, b).map(Ordering::is_eq);

    // (S1 > S2 AND NOT (S1 >= E2 AND E1 >= E2))
    // OR (S2 > S1 AND NOT (S2 >= E1 AND E2 >= E1))
    // OR (S1 = S2)
    let term1 = and3(
        gt(&start1, &start2),
        not3(and3(ge(&start1, &end2), ge(&end1, &end2))),
    );
    let term2 = and3(
        gt(&start2, &start1),
        not3(and3(ge(&start2, &end1), ge(&end2, &end1))),
    );
    let term3 = eq(&start1, &start2);
    let result = or3(or3(term1, term2), term3);
    Ok(result.map_or(ast::Value::Null, ast::Value::Bool))
}

/// Resolve one `OVERLAPS` side to concrete `(start, end)` temporal values. When the end expression
/// is the interval form (`ColumnType::Interval`), the real end is `start + interval`; a `NULL` start
/// or interval yields a `NULL` end.
fn overlaps_endpoints(
    start: &TypedExpr,
    end: &TypedExpr,
    row: &Row,
) -> Result<(ast::Value, ast::Value), Error> {
    let start_val = eval(start, row)?;
    let end_val = eval(end, row)?;
    let end_val = if end.ty == ColumnType::Interval {
        if matches!(start_val, ast::Value::Null) || matches!(end_val, ast::Value::Null) {
            ast::Value::Null
        } else {
            match interval_arith(ast::BinaryOp::Plus, &start_val, &end_val) {
                Some(res) => res?,
                None => {
                    return Err(Error::InvalidStatement(
                        "OVERLAPS interval end requires a temporal start".to_owned(),
                    ));
                },
            }
        }
    } else {
        end_val
    };
    Ok((start_val, end_val))
}

/// Normalize an `OVERLAPS` period to `(start, end)` per the reference engine:
/// a `NULL` start with a non-`NULL` end becomes `(end, NULL)`; a `start > end` pair swaps; every
/// other shape is left as-is (both-`NULL`, or a non-`NULL` start with a `NULL` end).
fn normalize_period(start: ast::Value, end: ast::Value) -> (ast::Value, ast::Value) {
    let start_null = matches!(start, ast::Value::Null);
    let end_null = matches!(end, ast::Value::Null);
    if start_null && !end_null {
        (end, ast::Value::Null)
    } else if !start_null && !end_null && overlaps_cmp(&start, &end) == Some(Ordering::Greater) {
        (end, start)
    } else {
        (start, end)
    }
}

/// Compare two temporal `OVERLAPS` endpoints on their canonical microsecond instant, returning
/// `None` if either is `NULL` (the source of `UNKNOWN` in the three-valued logic). A canonical
/// instant lets a `Date` start compare correctly against a `Timestamp` end produced by the interval
/// form, which the general [`compare`] cannot (it orders those by variant rank).
fn overlaps_cmp(a: &ast::Value, b: &ast::Value) -> Option<Ordering> {
    Some(overlaps_micros(a)?.cmp(&overlaps_micros(b)?))
}

/// The canonical microsecond instant of a temporal `OVERLAPS` endpoint, or `None` for `NULL`.
fn overlaps_micros(v: &ast::Value) -> Option<i64> {
    match v {
        ast::Value::Date(d) => Some(i64::from(*d) * MICROS_PER_DAY),
        ast::Value::Time(t) | ast::Value::Timestamp(t) | ast::Value::TimestampTz(t) => Some(*t),
        // NULL (the source of UNKNOWN) and any non-temporal variant map to `None`. The analyzer
        // restricts starts to temporal types and ends to that type or an INTERVAL (already added
        // into the start above), so no non-temporal, non-NULL variant actually reaches here.
        _ => None,
    }
}

/// Kleene three-valued `AND`: `false` dominates, `NULL` (`None`) otherwise unless both are `true`.
const fn and3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// Kleene three-valued `OR`: `true` dominates, `NULL` (`None`) otherwise unless both are `false`.
const fn or3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// Kleene three-valued `NOT`: `NULL` (`None`) negates to `NULL`.
const fn not3(a: Option<bool>) -> Option<bool> {
    match a {
        Some(b) => Some(!b),
        None => None,
    }
}

/// A *total* order over `f64` matching SQL semantics for `NaN`: every `NaN` is equal to every other
/// `NaN` and greater than every non-`NaN` value, and `-0.0` equals `0.0`. Unlike a bare `partial_cmp`
/// (which returns `None` for `NaN`, previously collapsed to `Equal` — making `NaN` compare equal to
/// *everything*, an intransitive non-order), this is consistent across `ORDER BY` / `DISTINCT` /
/// `GROUP BY` / `MIN` / `MAX`.
fn float_total_cmp(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        // Defined for all finite/infinite pairs; `-0.0`/`0.0` compare `Equal` (IEEE), as the standard
        // wants. The `unwrap_or` is unreachable here (neither side is `NaN`).
        (false, false) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
    }
}

/// Compare two values for `ORDER BY` / equality semantics, treating `NULL`
/// as greater than every concrete value — this gives `NULLs LAST` in
/// ascending sorts (and `NULLs FIRST` in descending, because the sort caller
/// reverses the ordering for `DESC`).
pub(crate) fn compare(left: &ast::Value, right: &ast::Value) -> Ordering {
    use crate::numeric::Decimal;
    use ast::Value::{
        Array, Bool, Date, Float, Int, Interval, Json, Null, Numeric, Text, Time, TimeTz,
        Timestamp, TimestampTz, Uuid,
    };
    match (left, right) {
        (Null, Null) => Ordering::Equal,
        (Null, _) => Ordering::Greater,
        (_, Null) => Ordering::Less,
        (Bool(a), Bool(b)) => a.cmp(b),
        (Float(a), Float(b)) => float_total_cmp(*a, *b),
        (Int(a), Float(b)) => float_total_cmp(*a as f64, *b),
        (Float(a), Int(b)) => float_total_cmp(*a, *b as f64),
        // Text, JSON, and TSVECTOR/TSQUERY all compare by their (canonical) string, so equality,
        // DISTINCT, and ORDER BY are stable for the text-backed types.
        // A `json` value compares by the canonical form of its value, the form a `jsonb` value
        // already holds, so `json` and `jsonb` order and group alike and the text a `json` value
        // keeps never decides equality.
        (ast::Value::JsonText(a), ast::Value::JsonText(b)) if a == b => Ordering::Equal,
        (ast::Value::JsonText(a), ast::Value::JsonText(b)) => {
            crate::json_text::canonical(a).cmp(&crate::json_text::canonical(b))
        },
        (ast::Value::JsonText(a), Json(b)) => {
            crate::json_text::canonical(a).as_ref().cmp(b.as_str())
        },
        (Json(a), ast::Value::JsonText(b)) => {
            a.as_str().cmp(crate::json_text::canonical(b).as_ref())
        },
        (Text(a), Text(b))
        | (Json(a), Json(b))
        | (ast::Value::Tsvector(a), ast::Value::Tsvector(b))
        | (ast::Value::Tsquery(a), ast::Value::Tsquery(b))
        | (ast::Value::Xml(a), ast::Value::Xml(b)) => a.cmp(b),
        // NUMERIC compares exactly with itself and with integers; against a float it falls back
        // to f64.
        (Numeric(a), Numeric(b)) => a.compare(b),
        (Numeric(a), Int(b)) => a.compare(&Decimal::from_i64(*b)),
        (Int(a), Numeric(b)) => Decimal::from_i64(*a).compare(b),
        (Numeric(a), Float(b)) => float_total_cmp(a.to_f64(), *b),
        (Float(a), Numeric(b)) => float_total_cmp(*a, b.to_f64()),
        // Temporal + UUID order by their backing representation. Only same-type
        // comparisons are well-defined; the analyzer rejects cross-type comparisons earlier. INT and
        // the i64-backed temporals share this arm (identical `i64` ordering).
        (Date(a), Date(b)) => a.cmp(b),
        (Int(a), Int(b))
        | (Time(a), Time(b))
        | (TimeTz(a), TimeTz(b))
        | (Timestamp(a), Timestamp(b))
        | (TimestampTz(a), TimestampTz(b)) => a.cmp(b),
        (Uuid(a), Uuid(b)) => a.cmp(b),
        // MACADDR orders by its six bytes as a big-endian integer — the raw byte order.
        (ast::Value::Macaddr(a), ast::Value::Macaddr(b)) => a.cmp(b),
        // MACADDR8 orders by its eight bytes as a big-endian integer — the raw byte order.
        (ast::Value::Macaddr8(a), ast::Value::Macaddr8(b)) => a.cmp(b),
        // INET/CIDR use the network comparison (family, masked prefix, mask, full address) — not a
        // plain byte order, so it cannot be an index key.
        (ast::Value::Inet(a), ast::Value::Inet(b)) => a.network_cmp(b),
        // BIT strings compare left to right, then the shorter first — the natural `Vec<bool>` order.
        (ast::Value::Bit(a), ast::Value::Bit(b)) => a.cmp(b),
        // Ranges order by empty-first, then lower bound, then upper bound.
        (ast::Value::Range(a), ast::Value::Range(b)) => a.range_cmp(b),
        // BYTEA orders lexicographically by raw byte.
        (ast::Value::Bytes(a), ast::Value::Bytes(b)) => a.cmp(b),
        // GEOMETRY has no natural order; compare by canonical text so DISTINCT / ORDER BY are stable.
        (ast::Value::Geometry(a), ast::Value::Geometry(b)) => {
            crate::geometry::format(a).cmp(&crate::geometry::format(b))
        },
        (Interval(a), Interval(b)) => a.compare(b),
        // Arrays order lexicographically by element, then by length. A user-visible array is
        // homogeneous (the column's element type), so element-wise `compare` is well-defined
        // there; a row-value `COUNT`'s internal composite key is not, and a cross-type element
        // pair reaches the type-rank arm below — which is why this must stay a full `compare`
        // recursion rather than a same-variant shortcut.
        (Array(a), Array(b)) => a
            .iter()
            .zip(b)
            .map(|(x, y)| compare(x, y))
            .find(|&o| o != Ordering::Equal)
            .unwrap_or_else(|| a.len().cmp(&b.len())),
        // Vectors order lexicographically by component (total order via `f32::total_cmp`), then by
        // length — used by DISTINCT / GROUP BY / ORDER BY on a VECTOR column.
        (ast::Value::Vector(a), ast::Value::Vector(b)) => a
            .iter()
            .zip(b)
            .map(|(x, y)| x.total_cmp(y))
            .find(|&o| o != Ordering::Equal)
            .unwrap_or_else(|| a.len().cmp(&b.len())),
        // ENUM orders by declaration-order ordinal, not the label's byte order — so `ORDER BY`,
        // `<`/`>`, MIN/MAX, and BETWEEN follow the `CREATE TYPE ... AS ENUM (...)` order. Two enum
        // values of different types never reach here (the analyzer rejects that comparison); within a
        // type the ordinal is a stable total order, and equal ordinals mean equal labels.
        (ast::Value::Enum { ordinal: a, .. }, ast::Value::Enum { ordinal: b, .. }) => a.cmp(b),
        // Different value types: order by a stable per-variant rank rather than collapsing to
        // `Equal`. Collapsing made `compare` non-antisymmetric, so two genuinely distinct
        // values (e.g. `1` and `'a'`) looked equal and were wrongly merged by DISTINCT / GROUP BY /
        // deduped in an ORDER BY. The analyzer rejects most cross-type comparisons earlier; this is
        // the last-resort total order for any pair that still reaches here.
        _ => type_rank(left).cmp(&type_rank(right)),
    }
}

/// Compare two `ORDER BY` key values honoring `ASC`/`DESC` and explicit `NULLS FIRST`/`LAST`.
///
/// With [`NullOrdering::Default`](ast::NullOrdering::Default) the result matches [`compare`] flipped
/// for `DESC` — i.e. the SQL default (NULLs last for `ASC`, first for `DESC`). An explicit
/// `FIRST`/`LAST` pins `NULL` placement regardless of the sort direction.
pub(crate) fn compare_order_key(
    a: &ast::Value,
    b: &ast::Value,
    ascending: bool,
    nulls: ast::NullOrdering,
) -> Ordering {
    let a_null = matches!(a, ast::Value::Null);
    let b_null = matches!(b, ast::Value::Null);
    if a_null != b_null && matches!(nulls, ast::NullOrdering::First | ast::NullOrdering::Last) {
        // Exactly one side is NULL and the clause pins where NULLs go — independent of ASC/DESC.
        let nulls_first = matches!(nulls, ast::NullOrdering::First);
        return if a_null == nulls_first {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let ord = compare(a, b);
    if ascending { ord } else { ord.reverse() }
}

/// Stable ordering rank per [`ast::Value`] variant, so [`compare`] is a total order across
/// different value types instead of collapsing them to `Equal`.
const fn type_rank(v: &ast::Value) -> u8 {
    use ast::Value::{
        Array, Bool, Date, Float, Int, Interval, Json, Null, Numeric, Text, Time, TimeTz,
        Timestamp, TimestampTz, Uuid,
    };
    match v {
        Null => 0,
        Bool(_) => 1,
        Int(_) => 2,
        Float(_) => 3,
        Numeric(_) => 4,
        Text(_) => 5,
        Json(_) | ast::Value::JsonText(_) => 6,
        Date(_) => 7,
        Time(_) => 8,
        Timestamp(_) => 9,
        TimestampTz(_) => 10,
        Uuid(_) => 11,
        Interval(_) => 12,
        Array(_) => 13,
        TimeTz(_) => 14,
        ast::Value::Vector(_) => 15,
        ast::Value::Bytes(_) => 16,
        ast::Value::Macaddr(_) => 17,
        ast::Value::Inet(_) => 18,
        ast::Value::Bit(_) => 19,
        ast::Value::Range(_) => 20,
        ast::Value::Macaddr8(_) => 21,
        ast::Value::Geometry(_) => 22,
        ast::Value::Tsvector(_) => 23,
        ast::Value::Tsquery(_) => 24,
        ast::Value::Xml(_) => 25,
        ast::Value::Enum { .. } => 26,
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-operator dispatch; splitting it would scatter the operator table"
)]
fn apply_binary(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
    result_ty: ColumnType,
) -> Result<ast::Value, Error> {
    use ast::BinaryOp as Op;
    // An operator reads a `json` operand as the `jsonb` value it spells, so every operator answers
    // for a `json` value what it answers for that value cast to `jsonb`.
    if let ast::Value::JsonText(doc) = left
        && matches!(
            op,
            Op::JsonGet | Op::JsonGetText | Op::JsonGetPath | Op::JsonGetPathText
        )
    {
        return json_text_op(op, doc, right);
    }
    // A comparison reads a `json` operand by `compare`, which orders it by its canonical form, or
    // by its text when `jsonb` cannot hold it, as DISTINCT, ORDER BY and index keys do. It never
    // fails: a comparison may run beside row-level security policies, on rows they hide, so it must
    // raise nothing that would quote such a row.
    if matches!(
        op,
        Op::Eq | Op::NotEq | Op::Lt | Op::LtEq | Op::Gt | Op::GtEq
    ) {
        return Ok(apply_comparison(op, left, right));
    }
    let read_as_jsonb;
    let (left, right) =
        if matches!(left, ast::Value::JsonText(_)) || matches!(right, ast::Value::JsonText(_)) {
            read_as_jsonb = (as_jsonb(left)?, as_jsonb(right)?);
            (read_as_jsonb.0.as_ref(), read_as_jsonb.1.as_ref())
        } else {
            (left, right)
        };
    match op {
        Op::And => Ok(apply_and(left, right)),
        Op::Or => Ok(apply_or(left, right)),
        Op::Eq | Op::NotEq | Op::Lt | Op::LtEq | Op::Gt | Op::GtEq => {
            Ok(apply_comparison(op, left, right))
        },
        // JSON `-` (delete a key / array index / key list) shares the `-` operator with arithmetic;
        // the JSON document on the left is what tells them apart.
        Op::Minus if matches!(left, ast::Value::Json(_)) => {
            let _tree = hold_document(Some(left))?;
            json_delete_op(left, right)
        },
        // Geometric point arithmetic (`+`/`-` vector add/sub, `*`/`/` complex mult/div); a geometry
        // operand distinguishes it from numeric arithmetic.
        Op::Plus | Op::Minus | Op::Multiply | Op::Divide
            if matches!(left, ast::Value::Geometry(_))
                || matches!(right, ast::Value::Geometry(_)) =>
        {
            apply_geom_arithmetic(op, left, right)
        },
        // INET arithmetic: `inet ± int` / `int + inet` (offset the address, → INET) and
        // `inet - inet` (address difference, → BIGINT); an inet operand routes here before the
        // generic numeric arithmetic.
        Op::Plus | Op::Minus
            if matches!(left, ast::Value::Inet(_)) || matches!(right, ast::Value::Inet(_)) =>
        {
            apply_inet_arithmetic(op, left, right)
        },
        // Range set operators `+` (union) / `*` (intersection) / `-` (difference); a range operand
        // routes here before the generic numeric arithmetic below (a range is not a number).
        Op::Plus | Op::Multiply | Op::Minus if has_range_operand(left, right) => {
            apply_range_setop(op, left, right)
        },
        Op::Plus | Op::Minus | Op::Multiply | Op::Divide | Op::Modulo => {
            apply_arithmetic(op, left, right, result_ty)
        },
        // Range strict-order predicates `<<` / `>>`; a range operand routes here before the INET
        // predicates that share these operators.
        Op::ShiftLeft | Op::ShiftRight if has_range_operand(left, right) => {
            apply_range_strict(op, left, right)
        },
        // Range boundary predicates `-|-` (adjacent), `&<` (does not extend right), `&>` (does not
        // extend left) — dedicated operators used by no other type, so no operand guard is needed.
        Op::RangeAdjacent | Op::RangeNotExtendRight | Op::RangeNotExtendLeft => {
            apply_range_bound_predicate(op, left, right)
        },
        // INET/CIDR network predicates share the `<<` / `>>` / `&&` operators.
        Op::ShiftLeft | Op::ShiftRight | Op::ArrayOverlap
            if matches!(left, ast::Value::Inet(_)) || matches!(right, ast::Value::Inet(_)) =>
        {
            Ok(apply_inet_predicate(op, left, right))
        },
        // MACADDR8 `&`/`|`: byte-wise AND / OR of two eight-byte addresses.
        Op::BitAnd | Op::BitOr if matches!(left, ast::Value::Macaddr8(_)) => {
            Ok(apply_macaddr8_bit_op(op, left, right))
        },
        Op::BitAnd | Op::BitOr if matches!(left, ast::Value::Macaddr(_)) => {
            Ok(apply_macaddr_bit_op(op, left, right))
        },
        // `#` (BitXor) is the geometric `lseg # lseg` intersection when an operand is geometry,
        // yielding the crossing point (or NULL); routed before the bit-string / integer XOR below.
        Op::BitXor
            if matches!(left, ast::Value::Geometry(_))
                || matches!(right, ast::Value::Geometry(_)) =>
        {
            Ok(geom_intersection_op(left, right))
        },
        // Full-text `||`: `tsvector || tsvector` (concat) and `tsquery || tsquery` (OR). Routed
        // before the bit/array/string `||` arms — a tsvector/tsquery operand is none of those.
        Op::Concat
            if matches!(left, ast::Value::Tsvector(_) | ast::Value::Tsquery(_))
                || matches!(right, ast::Value::Tsvector(_) | ast::Value::Tsquery(_)) =>
        {
            ts_concat_op(left, right)
        },
        // Full-text `&&`: `tsquery && tsquery` (AND). Routed before the geometry/range/array overlap.
        Op::ArrayOverlap
            if matches!(left, ast::Value::Tsquery(_))
                || matches!(right, ast::Value::Tsquery(_)) =>
        {
            ts_and_op(left, right)
        },
        // BIT-string operators: `&`/`|`/`#`, `<<`/`>>` (shift), and `||` (concat).
        Op::BitAnd | Op::BitOr | Op::BitXor | Op::ShiftLeft | Op::ShiftRight | Op::Concat
            if matches!(left, ast::Value::Bit(_)) =>
        {
            apply_bit_op(op, left, right)
        },
        Op::BitAnd | Op::BitOr | Op::BitXor | Op::ShiftLeft | Op::ShiftRight => {
            apply_bitwise(op, left, right, result_ty)
        },
        // Geometry predicates share `&&` (box overlap) and `@>`/`<@` (box↔point containment).
        Op::ArrayOverlap | Op::JsonContains | Op::JsonContainedBy
            if matches!(left, ast::Value::Geometry(_))
                || matches!(right, ast::Value::Geometry(_)) =>
        {
            Ok(apply_geom_predicate(op, left, right))
        },
        // Range predicates share `&&` (overlap) and `@>`/`<@` (containment) with the array forms.
        Op::ArrayOverlap | Op::JsonContains | Op::JsonContainedBy
            if matches!(left, ast::Value::Range(_)) || matches!(right, ast::Value::Range(_)) =>
        {
            apply_range_predicate(op, left, right)
        },
        // Element-set operators (overlap `&&`, containment `@>`/`<@`) are defined over a
        // single dimension; reject a multidimensional operand loudly rather than compute a wrong set.
        Op::ArrayOverlap => {
            reject_multidim_operand(left, right, "array overlap `&&`")?;
            Ok(apply_array_overlap(left, right))
        },
        Op::Concat => {
            // Array `||` over multidimensional operands could build a ragged result the metadata
            // functions assume is rectangular; reject it loudly (string `||` is unaffected).
            reject_multidim_operand(left, right, "array concatenation `||`")?;
            within_value_limit(concat_operand_len(left).saturating_add(concat_operand_len(right)))?;
            apply_concat(left, right)
        },
        Op::JsonContains | Op::JsonContainedBy => {
            reject_multidim_operand(left, right, "array containment `@>`/`<@`")?;
            // Two documents are both read whole, asked for together; arrays are compared as they
            // are. A container too large to read whole is read element by element.
            match hold_tree(document_tree(Some(left)).and(document_tree(Some(right)))) {
                Ok(_trees) => Ok(containment_op(op, left, right)),
                Err(refused) => {
                    let (container, contained) = if op == Op::JsonContains {
                        (left, right)
                    } else {
                        (right, left)
                    };
                    read_by_items(Op::JsonContains, container, contained).unwrap_or(Err(refused))
                },
            }
        },
        Op::JsonGet | Op::JsonGetText | Op::JsonGetPath | Op::JsonGetPathText => {
            match hold_document(Some(left)) {
                Ok(_tree) => Ok(json_op(op, left, right)),
                Err(refused) => read_by_items(op, left, right).unwrap_or(Err(refused)),
            }
        },
        Op::JsonDeletePath => {
            let _tree = hold_document(Some(left))?;
            json_delete_path_op(left, right)
        },
        Op::JsonExists | Op::JsonExistsAny | Op::JsonExistsAll => match hold_document(Some(left)) {
            Ok(_tree) => Ok(json_exists_op(op, left, right)),
            Err(refused) => read_by_items(op, left, right).unwrap_or(Err(refused)),
        },
        Op::VectorDistance => {
            vector_distance_op("<=>", crate::vector::cosine_distance, left, right)
        },
        // `<->` is the geometric distance (`point <-> point`, `box <-> box`) when an operand is
        // geometry, otherwise the vector L2 distance.
        Op::VectorL2Distance
            if matches!(left, ast::Value::Geometry(_))
                || matches!(right, ast::Value::Geometry(_)) =>
        {
            Ok(geom_distance_op(left, right))
        },
        // Full-text `tsquery <-> tsquery` — join with a phrase operator at distance 1.
        Op::VectorL2Distance
            if matches!(left, ast::Value::Tsquery(_))
                || matches!(right, ast::Value::Tsquery(_)) =>
        {
            ts_phrase_op(left, right)
        },
        Op::VectorL2Distance => vector_distance_op("<->", crate::vector::l2_distance, left, right),
        Op::VectorNegInnerProduct => {
            vector_distance_op("<#>", crate::vector::neg_inner_product, left, right)
        },
        Op::VectorL1Distance => vector_distance_op("<+>", crate::vector::l1_distance, left, right),
        // `@@` overloads on the left operand: a JSON document is a jsonpath predicate check, a
        // full-text operand is a `tsvector`/`tsquery` match.
        Op::TsMatch => match left {
            ast::Value::Json(_) => {
                let _tree = hold_document(Some(left))?;
                json_path_match_op(left, right)
            },
            _ => ts_match_op(left, right),
        },
        // `@?` — does the right jsonpath return any item for the left JSON value?
        Op::JsonPathExists => {
            let _tree = hold_document(Some(left))?;
            json_path_exists_op(left, right)
        },
        // `~=` geometric same-as.
        Op::GeomSameAs => Ok(geom_same_as_op(left, right)),
        // `?||` / `?-|` / `?#` geometric predicates.
        Op::GeomParallel | Op::GeomPerpendicular | Op::GeomIntersects => {
            Ok(geom_predicate_op(op, left, right))
        },
        // INET subnet-or-equal `<<=` / supernet-or-equal `>>=`.
        Op::InetSubnetEq | Op::InetSupernetEq => Ok(apply_inet_subnet_predicate(op, left, right)),
    }
}

/// Evaluate geometric point arithmetic: `+`/`-` (vector add/sub) and `*`/`/` (complex mult/div).
/// A `NULL` operand yields `NULL`; dividing by the zero point is a division-by-zero error.
fn apply_geom_arithmetic(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Result<ast::Value, Error> {
    use crate::geometry::GeomVal;
    use ast::BinaryOp as Op;
    // `path + path` concatenates the two vertex lists (open + open); a closed operand yields NULL.
    // Any other operator over paths is undefined and yields NULL.
    if let (
        ast::Value::Geometry(GeomVal::Path {
            points: ap,
            closed: ac,
        }),
        ast::Value::Geometry(GeomVal::Path {
            points: bp,
            closed: bc,
        }),
    ) = (left, right)
    {
        return Ok(match op {
            Op::Plus => crate::geometry::path_concat(ap, *ac, bp, *bc)
                .map_or(ast::Value::Null, ast::Value::Geometry),
            _ => ast::Value::Null,
        });
    }
    let (
        ast::Value::Geometry(GeomVal::Point { x: ax, y: ay }),
        ast::Value::Geometry(GeomVal::Point { x: bx, y: by }),
    ) = (left, right)
    else {
        return Ok(ast::Value::Null);
    };
    Ok(match op {
        Op::Plus => ast::Value::Geometry(crate::geometry::point_add(*ax, *ay, *bx, *by)),
        Op::Minus => ast::Value::Geometry(crate::geometry::point_sub(*ax, *ay, *bx, *by)),
        Op::Multiply => ast::Value::Geometry(crate::geometry::point_mul(*ax, *ay, *bx, *by)),
        Op::Divide => crate::geometry::point_div(*ax, *ay, *bx, *by)
            .map(ast::Value::Geometry)
            .ok_or(Error::DivisionByZero)?,
        _ => ast::Value::Null,
    })
}

/// Evaluate the geometric distance operator `<->`: Euclidean between two points, between two box
/// centers, from a circle to a point (gap to its boundary), or between two circles (gap between
/// boundaries). The `circle <-> point` form accepts either operand order. A `NULL` or mismatched
/// operand yields `NULL`.
fn geom_distance_op(left: &ast::Value, right: &ast::Value) -> ast::Value {
    use crate::geometry::GeomVal;
    match (left, right) {
        (
            ast::Value::Geometry(GeomVal::Point { x: ax, y: ay }),
            ast::Value::Geometry(GeomVal::Point { x: bx, y: by }),
        ) => ast::Value::Float(crate::geometry::point_distance(*ax, *ay, *bx, *by)),
        (
            ast::Value::Geometry(GeomVal::Box {
                high_x: a_hx,
                high_y: a_hy,
                low_x: a_lx,
                low_y: a_ly,
            }),
            ast::Value::Geometry(GeomVal::Box {
                high_x: b_hx,
                high_y: b_hy,
                low_x: b_lx,
                low_y: b_ly,
            }),
        ) => ast::Value::Float(crate::geometry::box_distance(
            *a_hx, *a_hy, *a_lx, *a_ly, *b_hx, *b_hy, *b_lx, *b_ly,
        )),
        // `circle <-> point`, either operand order.
        (
            ast::Value::Geometry(GeomVal::Circle { cx, cy, r }),
            ast::Value::Geometry(GeomVal::Point { x, y }),
        )
        | (
            ast::Value::Geometry(GeomVal::Point { x, y }),
            ast::Value::Geometry(GeomVal::Circle { cx, cy, r }),
        ) => ast::Value::Float(crate::geometry::circle_distance_point(*cx, *cy, *r, *x, *y)),
        // `circle <-> circle`.
        (
            ast::Value::Geometry(GeomVal::Circle {
                cx: acx,
                cy: acy,
                r: ar,
            }),
            ast::Value::Geometry(GeomVal::Circle {
                cx: bcx,
                cy: bcy,
                r: br,
            }),
        ) => ast::Value::Float(crate::geometry::circle_distance_circle(
            *acx, *acy, *ar, *bcx, *bcy, *br,
        )),
        // `lseg <-> point`, either operand order: distance to the nearest point on the segment.
        (
            ast::Value::Geometry(GeomVal::Lseg { x1, y1, x2, y2 }),
            ast::Value::Geometry(GeomVal::Point { x, y }),
        )
        | (
            ast::Value::Geometry(GeomVal::Point { x, y }),
            ast::Value::Geometry(GeomVal::Lseg { x1, y1, x2, y2 }),
        ) => ast::Value::Float(crate::geometry::lseg_distance_point(
            *x1, *y1, *x2, *y2, *x, *y,
        )),
        // `lseg <-> lseg`: 0 if they intersect, else the minimum endpoint-to-segment gap.
        (
            ast::Value::Geometry(GeomVal::Lseg {
                x1: ax1,
                y1: ay1,
                x2: ax2,
                y2: ay2,
            }),
            ast::Value::Geometry(GeomVal::Lseg {
                x1: bx1,
                y1: by1,
                x2: bx2,
                y2: by2,
            }),
        ) => ast::Value::Float(crate::geometry::lseg_distance_lseg(
            *ax1, *ay1, *ax2, *ay2, *bx1, *by1, *bx2, *by2,
        )),
        // `line <-> point`, either operand order: the perpendicular distance to the infinite line.
        (
            ast::Value::Geometry(GeomVal::Line { a, b, c }),
            ast::Value::Geometry(GeomVal::Point { x, y }),
        )
        | (
            ast::Value::Geometry(GeomVal::Point { x, y }),
            ast::Value::Geometry(GeomVal::Line { a, b, c }),
        ) => ast::Value::Float(crate::geometry::line_distance_point(*a, *b, *c, *x, *y)),
        // `line <-> line`: 0 if they cross, else the constant perpendicular gap between the parallels.
        (
            ast::Value::Geometry(GeomVal::Line {
                a: a1,
                b: b1,
                c: c1,
            }),
            ast::Value::Geometry(GeomVal::Line {
                a: a2,
                b: b2,
                c: c2,
            }),
        ) => ast::Value::Float(crate::geometry::line_distance_line(
            *a1, *b1, *c1, *a2, *b2, *c2,
        )),
        _ => ast::Value::Null,
    }
}

/// Evaluate the geometric intersection operator `#`: `lseg # lseg` yields the crossing `point` when
/// the two segments cross or touch at a single point, and `line # line` yields the crossing `point`
/// of two infinite lines; each is `NULL` when there is no single crossing point (collinear /
/// non-intersecting segments, or parallel lines). A `NULL` or otherwise-shaped operand yields `NULL`.
fn geom_intersection_op(left: &ast::Value, right: &ast::Value) -> ast::Value {
    use crate::geometry::GeomVal;
    match (left, right) {
        (
            ast::Value::Geometry(GeomVal::Lseg {
                x1: ax1,
                y1: ay1,
                x2: ax2,
                y2: ay2,
            }),
            ast::Value::Geometry(GeomVal::Lseg {
                x1: bx1,
                y1: by1,
                x2: bx2,
                y2: by2,
            }),
        ) => crate::geometry::lseg_intersection(*ax1, *ay1, *ax2, *ay2, *bx1, *by1, *bx2, *by2)
            .map_or(ast::Value::Null, ast::Value::Geometry),
        (
            ast::Value::Geometry(GeomVal::Line {
                a: a1,
                b: b1,
                c: c1,
            }),
            ast::Value::Geometry(GeomVal::Line {
                a: a2,
                b: b2,
                c: c2,
            }),
        ) => crate::geometry::line_intersection(*a1, *b1, *c1, *a2, *b2, *c2)
            .map_or(ast::Value::Null, ast::Value::Geometry),
        _ => ast::Value::Null,
    }
}

/// Evaluate the geometric set predicates: overlap `&&` (`box && box`, `circle && circle`) and
/// containment `@>`/`<@` (`box @> point`, `circle @> point`, `circle @> circle`). A `NULL` or
/// wrong-shape operand yields `NULL`.
fn apply_geom_predicate(op: ast::BinaryOp, left: &ast::Value, right: &ast::Value) -> ast::Value {
    use crate::geometry::GeomVal;
    use ast::BinaryOp as Op;
    match op {
        Op::ArrayOverlap => match (left, right) {
            (
                ast::Value::Geometry(GeomVal::Box {
                    high_x: a_hx,
                    high_y: a_hy,
                    low_x: a_lx,
                    low_y: a_ly,
                }),
                ast::Value::Geometry(GeomVal::Box {
                    high_x: b_hx,
                    high_y: b_hy,
                    low_x: b_lx,
                    low_y: b_ly,
                }),
            ) => ast::Value::Bool(crate::geometry::box_overlap(
                *a_hx, *a_hy, *a_lx, *a_ly, *b_hx, *b_hy, *b_lx, *b_ly,
            )),
            (
                ast::Value::Geometry(GeomVal::Circle {
                    cx: acx,
                    cy: acy,
                    r: ar,
                }),
                ast::Value::Geometry(GeomVal::Circle {
                    cx: bcx,
                    cy: bcy,
                    r: br,
                }),
            ) => ast::Value::Bool(crate::geometry::circle_overlap(
                *acx, *acy, *ar, *bcx, *bcy, *br,
            )),
            (
                ast::Value::Geometry(GeomVal::Polygon { points: a }),
                ast::Value::Geometry(GeomVal::Polygon { points: b }),
            ) => ast::Value::Bool(crate::geometry::polygon_overlaps(a, b)),
            _ => ast::Value::Null,
        },
        // `@>` is `container @> element`; `<@` is `element <@ container`, so the container/element
        // roles swap.
        Op::JsonContains => geom_contains(left, right),
        Op::JsonContainedBy => geom_contains(right, left),
        _ => ast::Value::Null,
    }
}

/// Whether `container` contains `element`, inclusive of the boundary: `box @> point`,
/// `circle @> point`, `circle @> circle`, `polygon @> point`, or `polygon @> polygon`. A `NULL` or
/// wrong-shape operand yields `NULL`.
fn geom_contains(container: &ast::Value, element: &ast::Value) -> ast::Value {
    use crate::geometry::GeomVal;
    match (container, element) {
        (
            ast::Value::Geometry(GeomVal::Box {
                high_x,
                high_y,
                low_x,
                low_y,
            }),
            ast::Value::Geometry(GeomVal::Point { x, y }),
        ) => ast::Value::Bool(crate::geometry::box_contains_point(
            *high_x, *high_y, *low_x, *low_y, *x, *y,
        )),
        (
            ast::Value::Geometry(GeomVal::Circle { cx, cy, r }),
            ast::Value::Geometry(GeomVal::Point { x, y }),
        ) => ast::Value::Bool(crate::geometry::circle_contains_point(*cx, *cy, *r, *x, *y)),
        (
            ast::Value::Geometry(GeomVal::Circle {
                cx: ocx,
                cy: ocy,
                r: or,
            }),
            ast::Value::Geometry(GeomVal::Circle {
                cx: icx,
                cy: icy,
                r: ir,
            }),
        ) => ast::Value::Bool(crate::geometry::circle_contains_circle(
            *ocx, *ocy, *or, *icx, *icy, *ir,
        )),
        (
            ast::Value::Geometry(GeomVal::Polygon { points }),
            ast::Value::Geometry(GeomVal::Point { x, y }),
        ) => ast::Value::Bool(crate::geometry::polygon_contains_point(points, *x, *y)),
        (
            ast::Value::Geometry(GeomVal::Polygon { points: outer }),
            ast::Value::Geometry(GeomVal::Polygon { points: inner }),
        ) => ast::Value::Bool(crate::geometry::polygon_contains_polygon(outer, inner)),
        _ => ast::Value::Null,
    }
}

/// Evaluate the geometric same-as operator `~=`: two values are equal when they are the same kind
/// and equal by coordinates (a box is compared in its normalized form). A `NULL` operand yields
/// `NULL`.
///
/// Two polygons are special-cased: structural `==` compares the vertex lists in strict order, but a
/// polygon `~=` (the reference engine's `poly_same`) treats a cyclic rotation or a reversal of the
/// same closed cycle as the same, so both `Polygon` operands route through
/// [`crate::geometry::polygon_same`]. Every other kind keeps the structural `==`.
fn geom_same_as_op(left: &ast::Value, right: &ast::Value) -> ast::Value {
    use crate::geometry::GeomVal;
    match (left, right) {
        (
            ast::Value::Geometry(GeomVal::Polygon { points: a }),
            ast::Value::Geometry(GeomVal::Polygon { points: b }),
        ) => ast::Value::Bool(crate::geometry::polygon_same(a, b)),
        (ast::Value::Geometry(a), ast::Value::Geometry(b)) => ast::Value::Bool(a == b),
        _ => ast::Value::Null,
    }
}

/// Evaluate a geometric predicate `?||` (parallel), `?-|` (perpendicular) or `?#` (intersects) over
/// two `lseg`s or two `line`s, yielding `BOOL`. `?||`/`?-|` delegate to the total cross/dot tests in
/// [`crate::geometry`]; `?#` is `lseg_intersection`/`line_intersection` `.is_some()`. A `NULL`
/// operand, a mismatched pair (`lseg` vs `line`), or a non-geometry operand yields `NULL`, mirroring
/// [`geom_same_as_op`].
fn geom_predicate_op(op: ast::BinaryOp, left: &ast::Value, right: &ast::Value) -> ast::Value {
    use crate::geometry::{self, GeomVal};
    let (ast::Value::Geometry(a), ast::Value::Geometry(b)) = (left, right) else {
        return ast::Value::Null;
    };
    let result = match (a, b) {
        (
            GeomVal::Lseg { x1, y1, x2, y2 },
            GeomVal::Lseg {
                x1: bx1,
                y1: by1,
                x2: bx2,
                y2: by2,
            },
        ) => match op {
            ast::BinaryOp::GeomParallel => {
                geometry::lseg_parallel(*x1, *y1, *x2, *y2, *bx1, *by1, *bx2, *by2)
            },
            ast::BinaryOp::GeomPerpendicular => {
                geometry::lseg_perpendicular(*x1, *y1, *x2, *y2, *bx1, *by1, *bx2, *by2)
            },
            _ => geometry::lseg_intersection(*x1, *y1, *x2, *y2, *bx1, *by1, *bx2, *by2).is_some(),
        },
        (
            GeomVal::Line {
                a: a1,
                b: b1,
                c: c1,
            },
            GeomVal::Line {
                a: a2,
                b: b2,
                c: c2,
            },
        ) => match op {
            ast::BinaryOp::GeomParallel => geometry::line_parallel(*a1, *b1, *a2, *b2),
            ast::BinaryOp::GeomPerpendicular => geometry::line_perpendicular(*a1, *b1, *a2, *b2),
            _ => geometry::line_intersection(*a1, *b1, *c1, *a2, *b2, *c2).is_some(),
        },
        // A mismatched pair (`lseg` vs `line`) or any other geometry kind is undefined here.
        _ => return ast::Value::Null,
    };
    ast::Value::Bool(result)
}

/// Evaluate `@@`: the left operand is the `tsvector` text form and the right the `tsquery`
/// text form; if that orientation fails to parse, the swapped orientation (`tsquery @@ tsvector`,
/// which the reference engine also accepts) is tried before reporting the original error. A `NULL` operand yields
/// `NULL`. The reference engine's `text @@ text` implicit-conversion overload (tokenize both sides) is not
/// implemented — a plain-text side fails the tsquery parse loudly rather than being reinterpreted.
/// Wrap a `real` (float4) result as a runtime [`ast::Value::Float`] whose text rendering matches
/// the reference engine's float4 output. `Value::Float` is `f64`, so the value is taken from the `f32`'s shortest
/// round-trip decimal — parsing that decimal to the nearest `f64` renders identically, whereas a
/// plain widening (`f64::from`) would print spurious trailing digits.
fn real_value(r: f32) -> ast::Value {
    ast::Value::Float(
        r.to_string()
            .parse::<f64>()
            .unwrap_or_else(|_| f64::from(r)),
    )
}

/// The Reciprocal Rank Fusion contribution `1/(k + rank)`. A rank below 1 (`RANK()`
/// always starts at 1) or a negative `k` is a loud domain error so a misplaced argument cannot
/// silently skew a fused score.
#[allow(
    clippy::cast_precision_loss,
    reason = "ranks and k are small counts, far inside f64's exact-integer range"
)]
fn rrf_score(rank: i64, k: i64) -> Result<ast::Value, Error> {
    if rank < 1 {
        return Err(Error::ArgumentOutOfDomain(format!(
            "rrf_score: rank must be >= 1 (RANK() starts at 1), got {rank}"
        )));
    }
    if k < 0 {
        return Err(Error::ArgumentOutOfDomain(format!(
            "rrf_score: k must be >= 0, got {k}"
        )));
    }
    Ok(ast::Value::Float(1.0 / (k as f64 + rank as f64)))
}

fn ts_match_op(left: &ast::Value, right: &ast::Value) -> Result<ast::Value, Error> {
    // Accept the native `tsvector`/`tsquery`, or a text operand (parsed as either). `ts_match` takes
    // `(tsvector, tsquery)`, so the fallback retry covers the swapped `tsquery @@ tsvector` order.
    let as_str = |v: &ast::Value| match v {
        ast::Value::Tsvector(s) | ast::Value::Tsquery(s) | ast::Value::Text(s) => Some(s.clone()),
        _ => None,
    };
    let (Some(l), Some(r)) = (as_str(left), as_str(right)) else {
        return Ok(ast::Value::Null);
    };
    match crate::fts::ts_match(&l, &r) {
        Ok(matched) => Ok(ast::Value::Bool(matched)),
        Err(first) => crate::fts::ts_match(&r, &l)
            .map(ast::Value::Bool)
            .map_err(|_| first),
    }
}

/// The `||` operator over a full-text operand: `tsvector || tsvector` concatenates (offsetting the
/// second's positions), `tsquery || tsquery` is OR. A `NULL` operand yields `NULL`.
fn ts_concat_op(left: &ast::Value, right: &ast::Value) -> Result<ast::Value, Error> {
    use ast::Value::{Null, Tsquery, Tsvector};
    match (left, right) {
        (Tsvector(a), Tsvector(b)) => crate::fts::tsvector_concat(a, b).map(Tsvector),
        (Tsquery(a), Tsquery(b)) => crate::fts::ts_or(a, b).map(Tsquery),
        // A `NULL` operand yields `NULL`; the analyzer admits only the matched-type pairs above, so
        // any other combination is a safe `NULL` too.
        _ => Ok(Null),
    }
}

/// The `&&` operator over a full-text operand: `tsquery && tsquery` is AND. A `NULL` operand yields
/// `NULL`.
/// `tsquery <-> tsquery` — join two queries with a phrase operator at distance 1. A text
/// operand is accepted too (parsed as a `tsquery`); a `NULL` operand yields `NULL`.
fn ts_phrase_op(left: &ast::Value, right: &ast::Value) -> Result<ast::Value, Error> {
    use ast::Value::{Null, Text, Tsquery};
    match (left, right) {
        (Tsquery(a) | Text(a), Tsquery(b) | Text(b)) => {
            crate::fts::tsquery_phrase(a, b, 1).map(Tsquery)
        },
        _ => Ok(Null),
    }
}

fn ts_and_op(left: &ast::Value, right: &ast::Value) -> Result<ast::Value, Error> {
    use ast::Value::{Null, Tsquery};
    match (left, right) {
        (Tsquery(a), Tsquery(b)) => crate::fts::ts_and(a, b).map(Tsquery),
        // A `NULL` (or any non-tsquery) operand yields `NULL`.
        _ => Ok(Null),
    }
}

/// Evaluate an integer bitwise operator `&` / `|` / `#` / `<<` / `>>`. A `NULL` operand yields
/// `NULL`; otherwise both operands are integers (the analyzer enforces this), and an operand that
/// does not fit the result width is an integer out-of-range error.
///
/// `&`, `|` and `#` act on the sign-extended 64-bit values, which gives the same bits at every
/// width. A shift is done in the width of the result type (the shifted operand's type): 64 bits for
/// `BIGINT`, 32 bits for `INT`, and 32 bits truncated to 16 for `SMALLINT`. The count is taken
/// modulo that 64 or 32 bit width, so a large or negative count is total rather than undefined and
/// bits shifted past the top are dropped (`1::bigint << 63` is the minimum `BIGINT`, `1::bigint << 64`
/// is `1`). `>>` is an arithmetic (sign-preserving) shift.
fn apply_bitwise(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
    result_ty: ColumnType,
) -> Result<ast::Value, Error> {
    use ast::BinaryOp as Op;
    let (ast::Value::Int(a), ast::Value::Int(b)) = (left, right) else {
        return Ok(ast::Value::Null);
    };
    // Every bitwise operator works within the result width. An operand that does not fit that width
    // (an INT-typed `SUM` past 2^31, say) is refused rather than silently truncated. A shift count
    // is only a count, so only the shifted value is checked for a shift.
    check_int_width(left, result_ty)?;
    if !matches!(op, Op::ShiftLeft | Op::ShiftRight) {
        check_int_width(right, result_ty)?;
    }
    let shift = |width: i64| u32::try_from(b.rem_euclid(width)).unwrap_or(0);
    // The narrower widths shift in 32 bits; the truncating `as` casts are the intended wrap.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a shift wraps within the operand width by definition"
    )]
    let narrow = |a: i64, left_shift: bool| -> i64 {
        let a = a as i32;
        let shifted = if left_shift {
            a.wrapping_shl(shift(32))
        } else {
            a.wrapping_shr(shift(32))
        };
        if result_ty == ColumnType::SmallInt {
            i64::from(shifted as i16)
        } else {
            i64::from(shifted)
        }
    };
    let wide = !matches!(result_ty, ColumnType::Int | ColumnType::SmallInt);
    let result = match op {
        Op::BitAnd => a & b,
        Op::BitOr => a | b,
        Op::BitXor => a ^ b,
        Op::ShiftLeft if wide => a.wrapping_shl(shift(64)),
        Op::ShiftRight if wide => a.wrapping_shr(shift(64)),
        Op::ShiftLeft => narrow(*a, true),
        Op::ShiftRight => narrow(*a, false),
        // Unreachable: only the bitwise/shift ops are routed here. A NULL is a safe fallback
        // (rather than silently applying a shift) should a future op be misrouted.
        _ => return Ok(ast::Value::Null),
    };
    Ok(ast::Value::Int(result))
}

/// Refuse an integer value that does not fit the width of `ty` (`SMALLINT`/`INT`; `BIGINT` and every
/// other type always pass) with the integer out-of-range error.
fn check_int_width(value: &ast::Value, ty: ColumnType) -> Result<(), Error> {
    if let ast::Value::Int(i) = value
        && int_value_bounds(ty).is_some_and(|(lo, hi)| *i < lo || *i > hi)
    {
        return Err(Error::IntegerOutOfRange);
    }
    Ok(())
}

/// Evaluate a MACADDR8 `&` / `|` operator — the byte-wise AND / OR of two eight-byte addresses. A
/// `NULL` operand yields `NULL`; both operands are MACADDR8 (the analyzer enforces this).
const fn apply_macaddr8_bit_op(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> ast::Value {
    use ast::BinaryOp as Op;
    let (ast::Value::Macaddr8(a), ast::Value::Macaddr8(b)) = (left, right) else {
        return ast::Value::Null;
    };
    match op {
        Op::BitAnd => ast::Value::Macaddr8(crate::macaddr8::and(*a, *b)),
        Op::BitOr => ast::Value::Macaddr8(crate::macaddr8::or(*a, *b)),
        _ => ast::Value::Null,
    }
}

/// Evaluate a MACADDR bit operator (`&` / `|`), byte-wise over the six-byte addresses. A
/// `NULL` operand yields `NULL`; both operands are MACADDR (the analyzer enforces this).
const fn apply_macaddr_bit_op(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> ast::Value {
    use ast::BinaryOp as Op;
    let (ast::Value::Macaddr(a), ast::Value::Macaddr(b)) = (left, right) else {
        return ast::Value::Null;
    };
    match op {
        Op::BitAnd => ast::Value::Macaddr(crate::macaddr::and(*a, *b)),
        Op::BitOr => ast::Value::Macaddr(crate::macaddr::or(*a, *b)),
        _ => ast::Value::Null,
    }
}

/// The error for a `GET_BIT`/`SET_BIT` index outside `0..len`.
fn bit_index_out_of_range(n: i64, len: usize) -> Error {
    Error::Coded {
        message: format!("bit index {n} out of valid range, 0..{len}"),
        sqlstate: "22003",
    }
}

/// The error for a `get_byte`/`set_byte` index outside a binary string, matching the reference
/// engine's wording (the valid range is `0..len-1`, and `0..-1` for an empty string).
fn byte_index_out_of_range(n: i64, len: usize) -> Error {
    let upper = i64::try_from(len).unwrap_or(i64::MAX) - 1;
    Error::Coded {
        message: format!("index {n} out of valid range, 0..{upper}"),
        sqlstate: "22003",
    }
}

/// Evaluate a `BIT`-string operator: `&`/`|`/`#` (bitwise, requiring equal lengths), `<<`/`>>`
/// (shift by an integer, keeping the length), or `||` (concatenate). A non-bit or `NULL` operand
/// yields `NULL`; mismatched lengths for a bitwise op raise a loud error.
fn apply_bit_op(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Result<ast::Value, Error> {
    use ast::BinaryOp as Op;
    let ast::Value::Bit(a) = left else {
        return Ok(ast::Value::Null);
    };
    Ok(match op {
        Op::BitAnd | Op::BitOr | Op::BitXor => {
            let ast::Value::Bit(b) = right else {
                return Ok(ast::Value::Null);
            };
            if a.len() != b.len() {
                return Err(Error::Coded {
                    message: "cannot apply a bitwise operator to bit strings of different sizes"
                        .to_owned(),
                    sqlstate: "22026",
                });
            }
            let bits = a
                .iter()
                .zip(b)
                .map(|(&x, &y)| match op {
                    Op::BitAnd => x & y,
                    Op::BitOr => x | y,
                    _ => x ^ y,
                })
                .collect();
            ast::Value::Bit(bits)
        },
        Op::ShiftLeft | Op::ShiftRight => {
            let ast::Value::Int(n) = right else {
                return Ok(ast::Value::Null);
            };
            ast::Value::Bit(crate::bit::shift(a, *n, op == Op::ShiftLeft))
        },
        Op::Concat => {
            let ast::Value::Bit(b) = right else {
                return Ok(ast::Value::Null);
            };
            let mut bits = a.clone();
            bits.extend_from_slice(b);
            ast::Value::Bit(bits)
        },
        _ => ast::Value::Null,
    })
}

/// Evaluate an `INET`/`CIDR` network predicate: `<<` (strictly contained by), `>>` (strictly
/// contains), or `&&` (overlaps). Networks are hierarchical, so overlap means one contains the
/// other. A non-network operand (e.g. a `NULL`) yields `NULL`.
fn apply_inet_predicate(op: ast::BinaryOp, left: &ast::Value, right: &ast::Value) -> ast::Value {
    use ast::BinaryOp as Op;
    let (ast::Value::Inet(a), ast::Value::Inet(b)) = (left, right) else {
        return ast::Value::Null;
    };
    let result = match op {
        Op::ShiftLeft => b.contains_or_equal(a) && a.masklen > b.masklen,
        Op::ShiftRight => a.contains_or_equal(b) && b.masklen > a.masklen,
        Op::ArrayOverlap => a.contains_or_equal(b) || b.contains_or_equal(a),
        _ => return ast::Value::Null,
    };
    ast::Value::Bool(result)
}

/// Evaluate the INET subnet-or-equal `<<=` / supernet-or-equal `>>=` predicates, as `BOOL`. `a <<= b`
/// is true when `b`'s network contains **or equals** `a`; `a >>= b` when `a`'s network contains or
/// equals `b`. A `NULL` operand yields `NULL`; a cross-family pair is `FALSE` (never an error), like
/// the strict `<<` / `>>`.
fn apply_inet_subnet_predicate(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> ast::Value {
    use ast::BinaryOp as Op;
    let (ast::Value::Inet(a), ast::Value::Inet(b)) = (left, right) else {
        return ast::Value::Null;
    };
    let result = match op {
        // `a <<= b` — `a` is contained-or-equal in `b`, i.e. `b` contains-or-equals `a`.
        Op::InetSubnetEq => b.contains_or_equal(a),
        // `a >>= b` — `a` contains-or-equals `b`.
        Op::InetSupernetEq => a.contains_or_equal(b),
        _ => return ast::Value::Null,
    };
    ast::Value::Bool(result)
}

/// Evaluate INET arithmetic: `inet + int` / `int + inet` / `inet - int` offset the address by the
/// integer (result `INET`, preserving the mask), and `inet - inet` is the signed address difference
/// (result `BIGINT`). A `NULL` operand yields `NULL`. An offset that leaves the family's address
/// range, a cross-family subtraction, and a difference that overflows `i64` are loud errors rather
/// than wrong values.
fn apply_inet_arithmetic(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Result<ast::Value, Error> {
    use ast::BinaryOp as Op;
    if matches!(left, ast::Value::Null) || matches!(right, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    let out_of_range = || Error::Coded {
        message: "inet value out of range".to_owned(),
        sqlstate: "22003", // numeric_value_out_of_range
    };
    match (op, left, right) {
        // `inet + int` and the commutative `int + inet`.
        (Op::Plus, ast::Value::Inet(a), ast::Value::Int(n))
        | (Op::Plus, ast::Value::Int(n), ast::Value::Inet(a)) => a
            .add_offset(*n)
            .map(ast::Value::Inet)
            .ok_or_else(out_of_range),
        // `inet - int`: offset by the negated integer.
        (Op::Minus, ast::Value::Inet(a), ast::Value::Int(n)) => n
            .checked_neg()
            .and_then(|d| a.add_offset(d))
            .map(ast::Value::Inet)
            .ok_or_else(out_of_range),
        // `inet - inet`: the signed address difference, as BIGINT.
        (Op::Minus, ast::Value::Inet(a), ast::Value::Inet(b)) => {
            if !a.same_family(b) {
                return Err(Error::InvalidParameterValue(
                    "cannot subtract addresses from different families".to_owned(),
                ));
            }
            a.diff(b).map(ast::Value::Int).ok_or_else(out_of_range)
        },
        // The analyzer rejects every other operand combination.
        _ => Ok(ast::Value::Null),
    }
}

/// Evaluate array overlap `a && b`: `TRUE` if the two arrays share at least one element. A
/// `NULL` array operand yields `NULL`; element comparison treats two `NULL` elements as unequal (a
/// `NULL` element never makes an overlap), matching `ARRAY_POSITION`'s search semantics.
fn apply_array_overlap(left: &ast::Value, right: &ast::Value) -> ast::Value {
    let (ast::Value::Array(a), ast::Value::Array(b)) = (left, right) else {
        return ast::Value::Null;
    };
    let overlap = a
        .iter()
        .any(|x| !matches!(x, ast::Value::Null) && b.iter().any(|y| value_eq(x, y)));
    ast::Value::Bool(overlap)
}

/// Evaluate `a <=> b` — cosine distance between two vectors, as `FLOAT`. A `NULL` operand
/// yields `NULL`; a dimension mismatch is a typed error (the analyzer rejects most cases earlier, but
/// a runtime mismatch is still possible across rows of differently-sized literals).
fn vector_distance_op(
    operator: &str,
    distance: fn(&[f32], &[f32]) -> Option<f64>,
    left: &ast::Value,
    right: &ast::Value,
) -> Result<ast::Value, Error> {
    match (left, right) {
        (ast::Value::Null, _) | (_, ast::Value::Null) => Ok(ast::Value::Null),
        (ast::Value::Vector(a), ast::Value::Vector(b)) => distance(a, b)
            .map(ast::Value::Float)
            .ok_or_else(|| vector_dim_mismatch(a.len(), b.len())),
        _ => Err(Error::TypeMismatch {
            context: format!("`{operator}` vector distance"),
            expected: ColumnType::Vector(0),
            found: runtime_type(right),
        }),
    }
}

/// Evaluate a vector distance function (`l2_distance` / `cosine_distance` / `inner_product`) on two
/// equal-length vectors, as `FLOAT`. The analyzer guarantees two `VECTOR` arguments; a
/// dimension mismatch is a typed runtime error.
fn eval_vector_distance(func: ast::ScalarFunc, args: &[ast::Value]) -> Result<ast::Value, Error> {
    use ast::ScalarFunc as F;
    let [ast::Value::Vector(a), ast::Value::Vector(b)] = args else {
        return Ok(ast::Value::Null);
    };
    let metric = match func {
        F::L2Distance => crate::vector::l2_distance,
        F::CosineDistance => crate::vector::cosine_distance,
        F::L1Distance => crate::vector::l1_distance,
        // The `inner_product()` function is the raw *positive* dot product `a · b`; only the `<#>`
        // operator negates it (for "smaller = closer" ordering).
        _ => crate::vector::dot,
    };
    metric(a, b)
        .map(ast::Value::Float)
        .ok_or_else(|| vector_dim_mismatch(a.len(), b.len()))
}

/// The runtime error for applying a vector op to two different-dimension vectors.
fn vector_dim_mismatch(a: usize, b: usize) -> Error {
    Error::InvalidParameterValue(format!(
        "vector distance requires equal dimensions, got {a} and {b}"
    ))
}

/// Evaluate `||` string concatenation: NULL if either operand is NULL, otherwise the two
/// text operands joined. The analyzer guarantees both operands are text.
fn apply_concat(left: &ast::Value, right: &ast::Value) -> Result<ast::Value, Error> {
    use ast::Value::{Array, Bytes, Json, Null, Text};
    // NULL-strict: a NULL operand yields NULL (matches the analyzer's `||` typing). Checked before
    // the JSON dispatch below so `j || NULL` stays NULL instead of failing to parse a document.
    if matches!(left, Null) || matches!(right, Null) {
        return Ok(Null);
    }
    // JSON `||` — merge/concatenate two documents. Checked before the text arms below: a
    // `json || text` pair reaching them would render the document as a string instead.
    if matches!(left, Json(_)) || matches!(right, Json(_)) {
        return json_concat_op(left, right);
    }
    Ok(match (left, right) {
        (Text(a), Text(b)) => {
            let mut out = String::with_capacity(a.len().saturating_add(b.len()));
            out.push_str(a);
            out.push_str(b);
            Text(out)
        },
        // One text side coerces the other scalar to its text output — the
        // analyzer's `check_concat` admits exactly the textout-able scalar set.
        (Text(a), other) if !matches!(other, Array(_) | Bytes(_)) => {
            Text(format!("{a}{}", concat_operand_text(other.clone())?))
        },
        (other, Text(b)) if !matches!(other, Array(_) | Bytes(_)) => {
            Text(format!("{}{b}", concat_operand_text(other.clone())?))
        },
        // BYTEA concatenation: append the two byte strings.
        (Bytes(a), Bytes(b)) => {
            let mut out = Vec::with_capacity(a.len() + b.len());
            out.extend_from_slice(a);
            out.extend_from_slice(b);
            Bytes(out)
        },
        // Array concatenation: merge two arrays, or append/prepend a single element.
        (Array(a), Array(b)) => {
            let mut out = Vec::with_capacity(a.len().saturating_add(b.len()));
            out.extend(a.iter().cloned());
            out.extend(b.iter().cloned());
            Array(out)
        },
        (Array(a), elem) => {
            let mut out = a.clone();
            out.push(elem.clone());
            Array(out)
        },
        (elem, Array(b)) => {
            let mut out = Vec::with_capacity(b.len() + 1);
            out.push(elem.clone());
            out.extend(b.iter().cloned());
            Array(out)
        },
        _ => Null,
    })
}

/// Evaluate `IS [NOT] DISTINCT FROM`: two NULLs are *not* distinct, exactly one NULL *is*
/// distinct, otherwise distinctness is inequality. Always boolean (never NULL); `negated` flips it.
fn apply_is_distinct_from(left: &ast::Value, right: &ast::Value, negated: bool) -> ast::Value {
    use ast::Value::Null;
    let distinct = match (left, right) {
        (Null, Null) => false,
        (Null, _) | (_, Null) => true,
        _ => compare(left, right) != Ordering::Equal,
    };
    ast::Value::Bool(distinct ^ negated)
}

/// Evaluate `IS [NOT] {TRUE|FALSE|UNKNOWN}` under three-valued logic. Always boolean (never
/// NULL): `UNKNOWN` matches a NULL operand; `negated` flips the result.
const fn apply_is_bool(value: &ast::Value, truth: ast::TruthValue, negated: bool) -> ast::Value {
    let base = match truth {
        ast::TruthValue::True => matches!(value, ast::Value::Bool(true)),
        ast::TruthValue::False => matches!(value, ast::Value::Bool(false)),
        ast::TruthValue::Unknown => matches!(value, ast::Value::Null),
    };
    ast::Value::Bool(base ^ negated)
}

/// Evaluate a range predicate: `&&` (overlap) or `@>` / `<@` (containment). A NULL operand yields
/// NULL. Containment takes either a range or a single element on the contained side; overlap takes
/// two ranges. The analyzer requires a matching element kind on both sides, so a shape this does not
/// recognize means the two layers disagree — report it rather than answer a question nobody asked.
fn apply_range_predicate(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Result<ast::Value, Error> {
    if matches!(left, ast::Value::Null) || matches!(right, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    let mismatch = || {
        Err(Error::InvalidStatement(
            "range predicate over operands of different element kinds".to_owned(),
        ))
    };
    if op == ast::BinaryOp::ArrayOverlap {
        return match (left, right) {
            (ast::Value::Range(a), ast::Value::Range(b)) if a.kind == b.kind => {
                Ok(ast::Value::Bool(a.overlaps(b)))
            },
            _ => mismatch(),
        };
    }
    // Orient so `container` is the side expected to hold the other.
    let (container, contained) = if op == ast::BinaryOp::JsonContains {
        (left, right)
    } else {
        (right, left)
    };
    let ast::Value::Range(outer) = container else {
        return mismatch();
    };
    match contained {
        ast::Value::Range(inner) if inner.kind == outer.kind => {
            Ok(ast::Value::Bool(outer.contains_range(inner)))
        },
        ast::Value::Range(_) => mismatch(),
        elem => Ok(ast::Value::Bool(outer.contains_elem(elem))),
    }
}

/// Whether either operand is a range value — the guard that routes the shared `+`/`*`/`-`/`<<`/`>>`
/// operators to the range set-ops before their numeric / INET meanings.
const fn has_range_operand(left: &ast::Value, right: &ast::Value) -> bool {
    matches!(left, ast::Value::Range(_)) || matches!(right, ast::Value::Range(_))
}

/// Evaluate a range set operator: `+` (union), `*` (intersection), or `-` (difference), yielding a
/// range. A NULL operand yields NULL. Both operands must be ranges of the same element kind — a
/// mismatch is a loud error, as in [`apply_range_predicate`]. A union or difference whose result
/// cannot be one contiguous range is a loud error; a disjoint intersection is the empty range.
fn apply_range_setop(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Result<ast::Value, Error> {
    use ast::BinaryOp as Op;
    if matches!(left, ast::Value::Null) || matches!(right, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    let mismatch = || {
        Error::InvalidStatement(
            "range set operator over operands of different element kinds".to_owned(),
        )
    };
    let (ast::Value::Range(a), ast::Value::Range(b)) = (left, right) else {
        return Err(mismatch());
    };
    if a.kind != b.kind {
        return Err(mismatch());
    }
    let noncontiguous = |what: &str| {
        Error::InvalidParameterValue(format!("result of range {what} would not be contiguous"))
    };
    let out = match op {
        Op::Plus => a.union(b).ok_or_else(|| noncontiguous("union"))?,
        Op::Multiply => a.intersect(b),
        Op::Minus => a.difference(b).ok_or_else(|| noncontiguous("difference"))?,
        // The dispatcher routes only these three operators here.
        _ => {
            return Err(Error::InvalidStatement(
                "unsupported range set operator".to_owned(),
            ));
        },
    };
    Ok(ast::Value::Range(Box::new(out)))
}

/// Evaluate a range strict-order predicate: `<<` (strictly left of) or `>>` (strictly right of), as
/// BOOL. A NULL operand yields NULL; operands of different element kinds are a loud error.
fn apply_range_strict(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Result<ast::Value, Error> {
    use ast::BinaryOp as Op;
    if matches!(left, ast::Value::Null) || matches!(right, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    let mismatch = || {
        Error::InvalidStatement(
            "range predicate over operands of different element kinds".to_owned(),
        )
    };
    let (ast::Value::Range(a), ast::Value::Range(b)) = (left, right) else {
        return Err(mismatch());
    };
    if a.kind != b.kind {
        return Err(mismatch());
    }
    let result = match op {
        Op::ShiftLeft => a.strictly_left_of(b),
        Op::ShiftRight => a.strictly_right_of(b),
        // The dispatcher routes only these two operators here.
        _ => {
            return Err(Error::InvalidStatement(
                "unsupported range predicate".to_owned(),
            ));
        },
    };
    Ok(ast::Value::Bool(result))
}

/// Evaluate a range boundary predicate: `-|-` (adjacent), `&<` (does not extend to the right of), or
/// `&>` (does not extend to the left of), as BOOL. A NULL operand yields NULL; operands of different
/// element kinds are a loud error, as in [`apply_range_strict`].
fn apply_range_bound_predicate(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Result<ast::Value, Error> {
    use ast::BinaryOp as Op;
    if matches!(left, ast::Value::Null) || matches!(right, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    let mismatch = || {
        Error::InvalidStatement(
            "range predicate over operands of different element kinds".to_owned(),
        )
    };
    let (ast::Value::Range(a), ast::Value::Range(b)) = (left, right) else {
        return Err(mismatch());
    };
    if a.kind != b.kind {
        return Err(mismatch());
    }
    let result = match op {
        Op::RangeAdjacent => a.adjacent(b),
        Op::RangeNotExtendRight => a.not_extend_right_of(b),
        Op::RangeNotExtendLeft => a.not_extend_left_of(b),
        // The dispatcher routes only these three operators here.
        _ => {
            return Err(Error::InvalidStatement(
                "unsupported range predicate".to_owned(),
            ));
        },
    };
    Ok(ast::Value::Bool(result))
}

/// Evaluate `@>` (contains) / `<@` (contained-by) over arrays or JSON. A NULL operand yields NULL.
/// For arrays, `a @> b` is true when every element of `b` is present in `a` (and `<@` is the mirror,
/// `b @> a`); element membership is by value equality. For JSON it delegates to [`json_op`]'s `@>`
/// with the container on the left (swapped for `<@`).
fn containment_op(op: ast::BinaryOp, left: &ast::Value, right: &ast::Value) -> ast::Value {
    if matches!(left, ast::Value::Null) || matches!(right, ast::Value::Null) {
        return ast::Value::Null;
    }
    // Orient the operands so `container` is the side expected to contain `contained`.
    let (container, contained) = if op == ast::BinaryOp::JsonContains {
        (left, right)
    } else {
        (right, left)
    };
    if let (ast::Value::Array(big), ast::Value::Array(small)) = (container, contained) {
        // A NULL element on the contained side is never matched, so its presence makes containment
        // false (mirroring the `&&` overlap path): the explicit `!matches!(elem, Null)` guard drops
        // it before any comparison, so a container NULL can never satisfy a contained NULL even
        // though `value_eq(Null, Null)` is itself true.
        let contained_all = small
            .iter()
            .all(|elem| !matches!(elem, ast::Value::Null) && big.iter().any(|b| value_eq(b, elem)));
        return ast::Value::Bool(contained_all);
    }
    // JSON containment: reuse the `@>` path with the container as the left document.
    json_op(ast::BinaryOp::JsonContains, container, contained)
}

/// The `jsonb` value a `json` value spells (its canonical form, the last of duplicate keys kept);
/// any other value as it is.
///
/// # Errors
/// The canonical form does not fit the statement's memory share, or `jsonb` cannot hold the
/// document (nesting deeper than it reads, or an escape it refuses): `22P02`, as the cast gives.
pub(crate) fn as_jsonb(value: &ast::Value) -> Result<Cow<'_, ast::Value>, Error> {
    let ast::Value::JsonText(text) = value else {
        return Ok(Cow::Borrowed(value));
    };
    let _tree = hold_tree(crate::json::tree_size(text))?;
    crate::json::canonicalize(text)
        .map(|canonical| Cow::Owned(ast::Value::Json(canonical)))
        .ok_or_else(|| invalid_cast(text, ColumnType::Jsonb))
}

/// Whether `func` reads a `json` argument as the `jsonb` value it spells ([`as_jsonb`]).
const fn reads_json_as_jsonb(func: ast::ScalarFunc) -> bool {
    use ast::ScalarFunc as F;
    matches!(
        func,
        F::JsonbStripNulls
            | F::JsonbPretty
            | F::JsonbExists
            | F::JsonbPathExists
            | F::JsonbPathMatch
            | F::JsonbExtractPath
            | F::JsonbExtractPathText
            | F::JsonbPathQueryFirst
            | F::JsonbPathQueryArray
            | F::JsonbSet
            | F::JsonbInsert
    )
}

/// Parse a text operand as a JSON document, so `j || '{"b":2}'` works without an explicit cast (the
/// same leniency `@>` gives its contained side). A `JSON` operand passes through unchanged.
///
/// # Errors
/// [`Error::InvalidValue`] when the text is not valid JSON — the reference engine rejects it too, so
/// reporting it beats silently yielding NULL.
fn json_operand(value: &ast::Value) -> Result<Cow<'_, str>, Error> {
    match value {
        ast::Value::Json(doc) => Ok(Cow::Borrowed(doc)),
        ast::Value::Text(s) => {
            let _tree = hold_tree(crate::json::tree_size(s))?;
            crate::json::canonicalize(s)
                .map(Cow::Owned)
                .ok_or_else(|| Error::InvalidValue {
                    ty: ColumnType::Json,
                    value: s.clone(),
                })
        },
        // The analyzer admits only JSON and TEXT on either side of a JSON `||`, so this is
        // unreachable from SQL; report it rather than inventing a document.
        _ => Err(Error::FunctionArgs(
            "JSON `||` operand is neither JSON nor text".to_owned(),
        )),
    }
}

/// Evaluate JSON `||`: merge two objects (right wins per key), concatenate two arrays, or pair the
/// operands into an array. Called only when the analyzer typed the result `JSON`.
///
/// # Errors
/// Propagates a text operand that is not valid JSON ([`json_operand`]).
fn json_concat_op(left: &ast::Value, right: &ast::Value) -> Result<ast::Value, Error> {
    let (a, b) = (json_operand(left)?, json_operand(right)?);
    // Both documents are read whole into trees before they are joined, the outer array or object of
    // the one grown by the members of the other; the document they make is written out beside them.
    let (a_tree, b_tree) = (crate::json::tree_size(&a), crate::json::tree_size(&b));
    let joined = crate::json::join_size(&a_tree, &b_tree);
    let _trees = hold_tree_beside(
        a_tree.and(b_tree).and(joined),
        crate::json::joined_text_bytes(&a, &b),
    )?;
    crate::json::concat(&a, &b).map_or_else(
        || {
            Err(Error::InvalidValue {
                ty: ColumnType::Json,
                value: a.clone().into_owned(),
            })
        },
        |doc| Ok(ast::Value::Json(doc)),
    )
}

/// Evaluate `json @? jsonpath` — whether the right jsonpath returns any item for the left JSON
/// value, as `BOOL`. A `NULL` operand yields `NULL`; an unsupported or invalid path is a loud
/// runtime error, exactly like `jsonb_path_exists`.
fn json_path_exists_op(left: &ast::Value, right: &ast::Value) -> Result<ast::Value, Error> {
    let (ast::Value::Json(doc) | ast::Value::Text(doc)) = left else {
        return Ok(ast::Value::Null);
    };
    let ast::Value::Text(path) = right else {
        return Ok(ast::Value::Null);
    };
    let matches =
        crate::json::path_query(doc, path).map_err(|why| jsonpath_error("@?", why, doc, path))?;
    Ok(ast::Value::Bool(!matches.is_empty()))
}

/// Evaluate `json @@ jsonpath` — the boolean result of a predicate-check jsonpath against the left
/// JSON value, as `BOOL`. A `NULL` operand yields `NULL`; a predicate whose result is unknown (or a
/// bare path that is not a single boolean value) yields `NULL`; an unusable path is a loud runtime
/// error, exactly like `jsonb_path_match`.
fn json_path_match_op(left: &ast::Value, right: &ast::Value) -> Result<ast::Value, Error> {
    let (ast::Value::Json(doc) | ast::Value::Text(doc)) = left else {
        return Ok(ast::Value::Null);
    };
    let ast::Value::Text(path) = right else {
        return Ok(ast::Value::Null);
    };
    let matched =
        crate::json::path_match(doc, path).map_err(|why| jsonpath_error("@@", why, doc, path))?;
    Ok(matched.map_or(ast::Value::Null, ast::Value::Bool))
}

/// Evaluate JSON `-`: remove an object member / array element by key (`TEXT`), an array element by
/// position (`INT`, negative counting from the end), or several keys at once (`TEXT[]`). A NULL
/// operand yields NULL.
///
/// # Errors
/// [`Error::Coded`] `22023` when the document's shape has nothing to delete — a scalar document, or
/// an integer index applied to an object. Both are errors in the reference engine, and a silently
/// unchanged document would hide the mistake.
fn json_delete_op(left: &ast::Value, right: &ast::Value) -> Result<ast::Value, Error> {
    use crate::json::DeleteRefusal;
    let ast::Value::Json(doc) = left else {
        return Ok(ast::Value::Null);
    };
    if matches!(right, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    let refuse = |r: DeleteRefusal| {
        Error::Coded {
            message: match r {
                DeleteRefusal::Scalar => "cannot delete from a scalar JSON value".to_owned(),
                DeleteRefusal::ObjectIndex => {
                    "cannot delete from a JSON object using an integer index".to_owned()
                },
            },
            sqlstate: "22023", // invalid_parameter_value
        }
    };
    let deleted = match right {
        ast::Value::Int(i) => crate::json::delete_index(doc, *i).map_err(refuse)?,
        // A `text[]` key list — or a bare `'{a,b}'` text form of one. A plain text key that is not
        // array syntax is a single key, which is the common `j - 'a'` case.
        ast::Value::Array(items) => {
            let mut keys = Vec::with_capacity(items.len());
            for item in items {
                let ast::Value::Text(s) = item else {
                    // A NULL element makes the whole key list unusable, as in the reference engine.
                    return Ok(ast::Value::Null);
                };
                keys.push(s.as_str());
            }
            crate::json::delete_keys(doc, &keys).map_err(refuse)?
        },
        ast::Value::Text(key) => crate::json::delete_keys(doc, &[key.as_str()]).map_err(refuse)?,
        _ => return Ok(ast::Value::Null),
    };
    Ok(deleted.map_or(ast::Value::Null, ast::Value::Json))
}

/// Evaluate JSON `#-`: delete the element at a `text[]` path. The path is a `text[]`, but a bare
/// text value (`'{a,b}'`) is coerced to one, exactly as `#>` does. A NULL operand — or a non-text
/// path element — yields NULL.
///
/// # Errors
/// [`Error::Coded`] `22023` when the whole document is a scalar (nothing to delete from), and
/// [`Error::Coded`] `22P02` when a path element addressing an array is not an integer — both matching
/// the reference engine, which errors rather than leaving the document unchanged.
fn json_delete_path_op(left: &ast::Value, right: &ast::Value) -> Result<ast::Value, Error> {
    use crate::json::DeletePathError;
    let ast::Value::Json(doc) = left else {
        return Ok(ast::Value::Null);
    };
    if matches!(right, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    // Resolve the right operand to a `text[]` path (a bare `'{a,b}'` is coerced), mirroring `#>`.
    let parsed;
    let items: &[ast::Value] = match right {
        ast::Value::Array(items) => items,
        ast::Value::Text(s) => match crate::executor::row::parse_array_text(s) {
            Some(v) => {
                parsed = v;
                &parsed
            },
            None => return Ok(ast::Value::Null),
        },
        _ => return Ok(ast::Value::Null),
    };
    let mut path = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ast::Value::Text(s) => path.push(s.as_str()),
            _ => return Ok(ast::Value::Null),
        }
    }
    match crate::json::delete_path(doc, &path) {
        Ok(deleted) => Ok(deleted.map_or(ast::Value::Null, ast::Value::Json)),
        Err(DeletePathError::ScalarRoot) => Err(Error::Coded {
            message: "cannot delete path in scalar".to_owned(),
            sqlstate: "22023", // invalid_parameter_value
        }),
        Err(DeletePathError::NonIntegerArrayIndex { position, element }) => Err(Error::Coded {
            message: format!(
                "path element at position {position} is not an integer: \"{element}\""
            ),
            sqlstate: "22P02", // invalid_text_representation
        }),
    }
}

/// Evaluate the JSON key-existence operators `?` (one key), `?|` (any key) and `?&` (all keys).
/// A NULL operand yields NULL; `?|` over an empty list is FALSE and `?&` over one is TRUE.
fn json_exists_op(op: ast::BinaryOp, left: &ast::Value, right: &ast::Value) -> ast::Value {
    let ast::Value::Json(doc) = left else {
        return ast::Value::Null;
    };
    if op == ast::BinaryOp::JsonExists {
        return match right {
            ast::Value::Text(key) => ast::Value::Bool(crate::json::has_key(doc, key)),
            _ => ast::Value::Null,
        };
    }
    // `?|` / `?&` take a `text[]`; a bare `'{a,b}'` text value is coerced to one, as for `#>`.
    let parsed;
    let items: &[ast::Value] = match right {
        ast::Value::Array(items) => items,
        ast::Value::Text(s) => match crate::executor::row::parse_array_text(s) {
            Some(v) => {
                parsed = v;
                &parsed
            },
            None => return ast::Value::Null,
        },
        _ => return ast::Value::Null,
    };
    let mut keys = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ast::Value::Text(s) => keys.push(s.as_str()),
            _ => return ast::Value::Null,
        }
    }
    ast::Value::Bool(if op == ast::BinaryOp::JsonExistsAny {
        crate::json::has_any_key(doc, &keys)
    } else {
        crate::json::has_all_keys(doc, &keys)
    })
}

/// Evaluate a JSON navigation operator: `->` (get as JSON), `->>` (get as text), `#>`/`#>>`
/// (path). A NULL operand or a missing field/element yields NULL. (`@>`/`<@` → [`containment_op`].)
fn json_op(op: ast::BinaryOp, left: &ast::Value, right: &ast::Value) -> ast::Value {
    let ast::Value::Json(doc) = left else {
        return ast::Value::Null;
    };
    match op {
        ast::BinaryOp::JsonGet => match right {
            ast::Value::Text(k) => {
                crate::json::get_field(doc, k).map_or(ast::Value::Null, ast::Value::Json)
            },
            ast::Value::Int(i) => {
                crate::json::get_index(doc, *i).map_or(ast::Value::Null, ast::Value::Json)
            },
            _ => ast::Value::Null,
        },
        ast::BinaryOp::JsonGetText => match right {
            ast::Value::Text(k) => {
                crate::json::get_field_text(doc, k).map_or(ast::Value::Null, ast::Value::Text)
            },
            ast::Value::Int(i) => {
                crate::json::get_index_text(doc, *i).map_or(ast::Value::Null, ast::Value::Text)
            },
            _ => ast::Value::Null,
        },
        ast::BinaryOp::JsonContains => match right {
            // `contains` parses both sides, so a raw text right operand works directly.
            ast::Value::Json(b) | ast::Value::Text(b) => {
                crate::json::contains(doc, b).map_or(ast::Value::Null, ast::Value::Bool)
            },
            _ => ast::Value::Null,
        },
        // `#>` / `#>>` — navigate a `text[]` path. The path is a `text[]`, but a bare text
        // value (`'{a,b}'`) is coerced to one here (SQL-standard). A non-text path element → NULL.
        ast::BinaryOp::JsonGetPath | ast::BinaryOp::JsonGetPathText => {
            let parsed;
            let items: &[ast::Value] = match right {
                ast::Value::Array(items) => items,
                ast::Value::Text(s) => match crate::executor::row::parse_array_text(s) {
                    Some(v) => {
                        parsed = v;
                        &parsed
                    },
                    None => return ast::Value::Null,
                },
                _ => return ast::Value::Null,
            };
            let mut path = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    ast::Value::Text(s) => path.push(s.as_str()),
                    _ => return ast::Value::Null,
                }
            }
            if op == ast::BinaryOp::JsonGetPath {
                crate::json::get_path(doc, &path).map_or(ast::Value::Null, ast::Value::Json)
            } else {
                crate::json::get_path_text(doc, &path).map_or(ast::Value::Null, ast::Value::Text)
            }
        },
        _ => ast::Value::Null,
    }
}

const fn apply_and(left: &ast::Value, right: &ast::Value) -> ast::Value {
    use ast::Value::{Bool, Null};
    match (left, right) {
        (Bool(false), _) | (_, Bool(false)) => Bool(false),
        (Bool(true), Bool(true)) => Bool(true),
        _ => Null,
    }
}

const fn apply_or(left: &ast::Value, right: &ast::Value) -> ast::Value {
    use ast::Value::{Bool, Null};
    match (left, right) {
        (Bool(true), _) | (_, Bool(true)) => Bool(true),
        (Bool(false), Bool(false)) => Bool(false),
        _ => Null,
    }
}

fn apply_comparison(op: ast::BinaryOp, left: &ast::Value, right: &ast::Value) -> ast::Value {
    if matches!(left, ast::Value::Null) || matches!(right, ast::Value::Null) {
        return ast::Value::Null;
    }
    let ordering = compare(left, right);
    let result = match op {
        ast::BinaryOp::Eq => ordering == Ordering::Equal,
        ast::BinaryOp::NotEq => ordering != Ordering::Equal,
        ast::BinaryOp::Lt => ordering == Ordering::Less,
        ast::BinaryOp::LtEq => ordering != Ordering::Greater,
        ast::BinaryOp::Gt => ordering == Ordering::Greater,
        ast::BinaryOp::GtEq => ordering != Ordering::Less,
        _ => return ast::Value::Null,
    };
    ast::Value::Bool(result)
}

/// Microseconds in a day (for DATE → micros promotion in interval arithmetic).
const MICROS_PER_DAY: i64 = 86_400 * 1_000_000;

/// A temporal result outside the timestamp range (`22008`).
fn timestamp_overflow() -> Error {
    Error::DatetimeOverflow("timestamp out of range".to_owned())
}

/// An interval result whose months, days or microseconds do not fit their field (`22008`).
pub(super) fn interval_overflow() -> Error {
    Error::DatetimeOverflow("INTERVAL arithmetic overflow".to_owned())
}

/// `interval * number` (either order) and `interval / number`, or `None` when the operands are not
/// such a pair. An integer factor scales each field exactly; a float or numeric factor, and every
/// divisor, scales fractionally and carries the fractions down (`INTERVAL '1 month' * 1.5` is
/// `1 mon 15 days`, see `Interval::checked_mul_f64`). `Some(Err(_))` reports an overflow or a zero
/// divisor.
#[allow(
    clippy::cast_precision_loss,
    reason = "an integer divisor past 2^53 loses only precision far below a microsecond"
)]
fn interval_scale_op(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Option<Result<ast::Value, Error>> {
    use ast::Value::{Float, Int, Interval, Numeric};
    let overflow = interval_overflow;
    if op == ast::BinaryOp::Multiply {
        let (iv, factor) = match (left, right) {
            (Interval(iv), Int(n)) | (Int(n), Interval(iv)) => {
                return Some(iv.checked_mul(*n).map(Interval).ok_or_else(overflow));
            },
            (Interval(iv), Float(f)) | (Float(f), Interval(iv)) => (iv, *f),
            (Interval(iv), Numeric(d)) | (Numeric(d), Interval(iv)) => (iv, d.to_f64()),
            _ => return None,
        };
        return Some(
            iv.checked_mul_f64(factor)
                .map(Interval)
                .ok_or_else(overflow),
        );
    }
    let Interval(iv) = left else {
        return None;
    };
    let divisor = match right {
        Int(n) => *n as f64,
        Float(f) => *f,
        Numeric(d) => d.to_f64(),
        _ => return None,
    };
    if divisor == 0.0 {
        return Some(Err(Error::DivisionByZero));
    }
    Some(
        iv.checked_div_f64(divisor)
            .map(Interval)
            .ok_or_else(overflow),
    )
}

/// INTERVAL / temporal `+`/`-`: `interval ± interval`, and `temporal ± interval` (DATE
/// promotes to TIMESTAMP via calendar-aware addition). Returns `None` for non-interval cases so the
/// caller falls back to numeric arithmetic; `Some(Err(_))` when the interval arithmetic overflows
/// — a wrong duration must not be produced as success.
fn interval_arith(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Option<Result<ast::Value, Error>> {
    use ast::Value::{Date, Int, Interval, Time, Timestamp, TimestampTz};
    let overflow = interval_overflow;
    if matches!(op, ast::BinaryOp::Multiply | ast::BinaryOp::Divide) {
        return interval_scale_op(op, left, right);
    }
    let add = matches!(op, ast::BinaryOp::Plus);
    if !add && !matches!(op, ast::BinaryOp::Minus) {
        return None;
    }
    let date_overflow = || Error::DatetimeOverflow("DATE arithmetic out of range".to_owned());
    // `date ± integer` (whole days, result DATE) and `date - date` (day count, result INTEGER).
    // A DATE is `i32` days since the epoch; the day arithmetic is done in `i64` then range-checked.
    let date_plus_days = |d: i32, days: i64| -> Result<ast::Value, Error> {
        i64::from(d)
            .checked_add(days)
            .and_then(|v| i32::try_from(v).ok())
            .map(Date)
            .ok_or_else(date_overflow)
    };
    match (left, right) {
        // `date + time` (either order) is the TIMESTAMP at that wall-clock time of the day.
        (Date(d), Time(t)) | (Time(t), Date(d)) if add => {
            return Some(
                i64::from(*d)
                    .checked_mul(MICROS_PER_DAY)
                    .and_then(|midnight| midnight.checked_add(*t))
                    .map(Timestamp)
                    .ok_or_else(date_overflow),
            );
        },
        (Date(d), Int(n)) => {
            let days = if add { Some(*n) } else { n.checked_neg() };
            return Some(
                days.ok_or_else(date_overflow)
                    .and_then(|days| date_plus_days(*d, days)),
            );
        },
        (Int(n), Date(d)) if add => return Some(date_plus_days(*d, *n)),
        (Date(a), Date(b)) if !add => return Some(Ok(Int(i64::from(*a) - i64::from(*b)))),
        // `timestamp - timestamp` (same kind) → INTERVAL: whole days split out of the micro span,
        // months left zero (the elapsed time is calendar-agnostic), matching the standard form.
        (Timestamp(a), Timestamp(b)) | (TimestampTz(a), TimestampTz(b)) if !add => {
            return Some(a.checked_sub(*b).ok_or_else(overflow).and_then(|micros| {
                let days = i32::try_from(micros / MICROS_PER_DAY).map_err(|_| overflow())?;
                Ok(Interval(crate::interval::Interval {
                    months: 0,
                    days,
                    micros: micros % MICROS_PER_DAY,
                }))
            }));
        },
        _ => {},
    }
    // The interval applied to a temporal, with sign per `op` (negation can itself overflow). A
    // result outside the timestamp range is an error, never a clamped instant.
    let apply = |ts: i64, iv: &crate::interval::Interval| -> Result<i64, Error> {
        let iv = if add {
            *iv
        } else {
            iv.checked_neg().ok_or_else(overflow)?
        };
        crate::temporal::add_interval_to_micros(ts, iv.months, iv.days, iv.micros)
            .ok_or_else(timestamp_overflow)
    };
    // A DATE operand is taken at its midnight.
    let midnight = |d: i32| -> Result<i64, Error> {
        i64::from(d)
            .checked_mul(MICROS_PER_DAY)
            .ok_or_else(timestamp_overflow)
    };
    match (left, right) {
        (Interval(a), Interval(b)) => Some(
            if add {
                a.checked_add(b)
            } else {
                a.checked_sub(b)
            }
            .map(Interval)
            .ok_or_else(overflow),
        ),
        (Timestamp(t), Interval(iv)) => Some(apply(*t, iv).map(Timestamp)),
        (TimestampTz(t), Interval(iv)) => Some(apply(*t, iv).map(TimestampTz)),
        (Date(d), Interval(iv)) => Some(midnight(*d).and_then(|ts| apply(ts, iv)).map(Timestamp)),
        // `interval + temporal` (commutative; only for `+`).
        (Interval(iv), Timestamp(t)) if add => Some(apply(*t, iv).map(Timestamp)),
        (Interval(iv), TimestampTz(t)) if add => Some(apply(*t, iv).map(TimestampTz)),
        (Interval(iv), Date(d)) if add => {
            Some(midnight(*d).and_then(|ts| apply(ts, iv)).map(Timestamp))
        },
        // `time ± interval` wraps within the 24-hour clock, using only the interval's sub-day
        // microseconds — a whole-day (or month) component contributes nothing to a clock time,
        // matching the reference. `time - time` is the elapsed
        // interval, signed.
        // The interval is reduced modulo one day FIRST (`iv.micros` is an
        // unbounded i64, so adding it raw could overflow into wrap-garbage — a silent wrong
        // clock time in release); both operands are then < MICROS_PER_DAY and the sum cannot
        // overflow. This is also the stated semantics exactly: only the sub-day part matters.
        (Time(t), Interval(iv)) => {
            let sub_day = iv.micros.rem_euclid(MICROS_PER_DAY);
            let delta = if add {
                sub_day
            } else {
                MICROS_PER_DAY - sub_day
            };
            Some(Ok(Time((t + delta).rem_euclid(MICROS_PER_DAY))))
        },
        (Interval(iv), Time(t)) if add => {
            let sub_day = iv.micros.rem_euclid(MICROS_PER_DAY);
            Some(Ok(Time((t + sub_day).rem_euclid(MICROS_PER_DAY))))
        },
        (Time(a), Time(b)) if !add => Some(Ok(Interval(crate::interval::Interval {
            months: 0,
            days: 0,
            micros: a - b,
        }))),
        _ => None,
    }
}

/// Element-wise vector arithmetic (`+`/`-`/`*` over two same-dimension vectors), producing a vector.
/// The analyzer guarantees the operator and that both operands are vectors; a runtime dimension
/// mismatch is a typed error, like the vector distance operators.
fn vector_arithmetic(op: ast::BinaryOp, a: &[f32], b: &[f32]) -> Result<ast::Value, Error> {
    use ast::BinaryOp as Op;
    if a.len() != b.len() {
        return Err(Error::TypeMismatch {
            context: "vector arithmetic".to_owned(),
            expected: ColumnType::Vector(a.len() as u32),
            found: ColumnType::Vector(b.len() as u32),
        });
    }
    let out: Vec<f32> = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| match op {
            Op::Plus => x + y,
            Op::Minus => x - y,
            Op::Multiply => x * y,
            // The analyzer admits only `+`/`-`/`*` for vector operands.
            _ => x,
        })
        .collect();
    Ok(ast::Value::Vector(out))
}

fn apply_arithmetic(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
    result_ty: ColumnType,
) -> Result<ast::Value, Error> {
    if matches!(left, ast::Value::Null) || matches!(right, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    // Element-wise vector arithmetic (`+`/`-`/`*` over two same-dimension vectors).
    if let (ast::Value::Vector(a), ast::Value::Vector(b)) = (left, right) {
        return vector_arithmetic(op, a, b);
    }
    // INTERVAL / temporal arithmetic dispatches on operand types.
    if let Some(result) = interval_arith(op, left, right) {
        return result;
    }
    if matches!(result_ty, ColumnType::Numeric { .. }) {
        numeric_op(op, left, right)
    } else if result_ty == ColumnType::Float {
        let value = float_op(op, to_f64(left), to_f64(right))?;
        Ok(ast::Value::Float(value))
    } else {
        // `int_op` guards i64 overflow; a result type narrower than `BIGINT` additionally enforces
        // its declared width, so `int4 + int4` overflows at 2^31 exactly as the reference engine does.
        let value = int_op(op, to_i64(left)?, to_i64(right)?)?;
        if int_value_bounds(result_ty).is_some_and(|(lo, hi)| value < lo || value > hi) {
            return Err(Error::IntegerOutOfRange);
        }
        Ok(ast::Value::Int(value))
    }
}

/// The closed range `[lo, hi]` a value of integer type `ty` must fit, or `None` for `BIGINT` (the full
/// `i64`, already guarded against overflow by `int_op`) and any non-integer type. `SMALLINT`/`INT`
/// expressions enforce the same 16-/32-bit bounds the reference engine applies in arithmetic and casts — the bound the
/// storage layer already enforces on write.
pub(crate) fn int_value_bounds(ty: ColumnType) -> Option<(i64, i64)> {
    match ty {
        ColumnType::SmallInt => Some((i64::from(i16::MIN), i64::from(i16::MAX))),
        ColumnType::Int => Some((i64::from(i32::MIN), i64::from(i32::MAX))),
        _ => None,
    }
}

/// Exact decimal arithmetic for NUMERIC operands. Integers coerce to scale-0 decimals;
/// overflow surfaces as an error rather than wrapping, and division/modulo by zero is rejected.
fn numeric_op(
    op: ast::BinaryOp,
    left: &ast::Value,
    right: &ast::Value,
) -> Result<ast::Value, Error> {
    use crate::numeric::Decimal;
    use ast::BinaryOp as Op;
    let to_dec = |v: &ast::Value| -> Option<Decimal> {
        match v {
            ast::Value::Numeric(d) => Some(*d),
            ast::Value::Int(i) => Some(Decimal::from_i64(*i)),
            _ => None,
        }
    };
    // The exact result would exceed NUMERIC's 38-significant-digit capacity (`i128` mantissa —
    // the cap most engines besides the reference engine's arbitrary-precision NUMERIC declare). Loud, with the
    // standard out-of-range code, so an app sees a documented limit rather than a generic error
    // (lifting the cap would be a deliberate design change).
    let overflow = || Error::Coded {
        message: "numeric value exceeds the 38-digit precision limit".to_owned(),
        sqlstate: "22003", // numeric_value_out_of_range
    };
    // Defensive: the analyzer only routes Numeric/Int operands here.
    let (Some(a), Some(b)) = (to_dec(left), to_dec(right)) else {
        return Ok(ast::Value::Null);
    };
    // A NaN operand propagates through every operator — including `NaN / 0` and `NaN % 0`, which are
    // NaN rather than a division-by-zero error, so this precedes the zero-divisor checks below.
    if a.is_nan() || b.is_nan() {
        return Ok(ast::Value::Numeric(Decimal::nan()));
    }
    let result = match op {
        Op::Plus => a.checked_add(&b).ok_or_else(overflow)?,
        Op::Minus => a.checked_sub(&b).ok_or_else(overflow)?,
        Op::Multiply => a.checked_mul(&b).ok_or_else(overflow)?,
        Op::Divide => {
            if b.is_zero() {
                return Err(Error::DivisionByZero);
            }
            a.checked_div(&b).ok_or_else(overflow)?
        },
        Op::Modulo => {
            if b.is_zero() {
                return Err(Error::DivisionByZero);
            }
            a.checked_rem(&b).ok_or_else(overflow)?
        },
        _ => return Ok(ast::Value::Null),
    };
    Ok(ast::Value::Numeric(result))
}

fn float_op(op: ast::BinaryOp, l: f64, r: f64) -> Result<f64, Error> {
    use ast::BinaryOp as Op;
    let result = match op {
        Op::Plus => l + r,
        Op::Minus => l - r,
        Op::Multiply => l * r,
        Op::Divide => {
            if r == 0.0 {
                return Err(Error::DivisionByZero);
            }
            l / r
        },
        Op::Modulo => {
            if r == 0.0 {
                return Err(Error::DivisionByZero);
            }
            l % r
        },
        _ => 0.0,
    };
    // A finite computation that produced an infinity has overflowed the double-precision range: the
    // reference engine raises this rather than returning `inf`. An operation with an already-infinite
    // operand (e.g. `'Infinity'::float8 + 1`) keeps its infinite result and is not an overflow.
    if result.is_infinite() && l.is_finite() && r.is_finite() {
        return Err(Error::Coded {
            message: "value out of range: overflow".to_owned(),
            sqlstate: "22003",
        });
    }
    Ok(result)
}

pub(crate) fn int_op(op: ast::BinaryOp, l: i64, r: i64) -> Result<i64, Error> {
    use ast::BinaryOp as Op;
    // Integer arithmetic errors on overflow rather than wrapping silently — a wrapped
    // counter/financial value is catastrophic-but-silent. `checked_div`/`checked_rem` also catch
    // the `i64::MIN / -1` overflow; division by zero keeps its dedicated error.
    match op {
        Op::Plus => l.checked_add(r).ok_or(Error::IntegerOutOfRange),
        Op::Minus => l.checked_sub(r).ok_or(Error::IntegerOutOfRange),
        Op::Multiply => l.checked_mul(r).ok_or(Error::IntegerOutOfRange),
        Op::Divide => {
            if r == 0 {
                return Err(Error::DivisionByZero);
            }
            l.checked_div(r).ok_or(Error::IntegerOutOfRange)
        },
        Op::Modulo => {
            if r == 0 {
                return Err(Error::DivisionByZero);
            }
            l.checked_rem(r).ok_or(Error::IntegerOutOfRange)
        },
        _ => Ok(0),
    }
}

fn apply_unary(op: ast::UnaryOp, value: &ast::Value) -> Result<ast::Value, Error> {
    if matches!(value, ast::Value::Null) {
        return Ok(ast::Value::Null);
    }
    Ok(match op {
        ast::UnaryOp::Not => match value {
            ast::Value::Bool(b) => ast::Value::Bool(!*b),
            _ => ast::Value::Null,
        },
        ast::UnaryOp::Negate => match value {
            // `-i64::MIN` overflows (no positive counterpart); error rather than wrap.
            ast::Value::Int(i) => ast::Value::Int(i.checked_neg().ok_or(Error::IntegerOutOfRange)?),
            ast::Value::Float(f) => ast::Value::Float(-*f),
            ast::Value::Numeric(d) => ast::Value::Numeric(d.neg()),
            _ => ast::Value::Null,
        },
        // Unary plus returns a numeric operand unchanged (the analyzer already rejected non-numeric).
        ast::UnaryOp::Plus => match value {
            ast::Value::Int(_) | ast::Value::Float(_) | ast::Value::Numeric(_) => value.clone(),
            _ => ast::Value::Null,
        },
        // `~` complements every bit of an integer or a MACADDR8 (the analyzer rejected other types).
        ast::UnaryOp::BitNot => match value {
            ast::Value::Int(i) => ast::Value::Int(!*i),
            ast::Value::Macaddr8(m) => ast::Value::Macaddr8(crate::macaddr8::complement(*m)),
            ast::Value::Macaddr(m) => ast::Value::Macaddr(crate::macaddr::complement(*m)),
            ast::Value::Bit(b) => ast::Value::Bit(crate::bit::complement(b)),
            _ => ast::Value::Null,
        },
        // `@@` — the center point of a box, circle, lseg, or polygon.
        ast::UnaryOp::GeomCenter => geom_center(value),
        // `!!` — negate a tsquery.
        ast::UnaryOp::TsqueryNot => match value {
            ast::Value::Tsquery(q) => ast::Value::Tsquery(crate::fts::ts_not(q)?),
            _ => ast::Value::Null,
        },
    })
}

/// Evaluate the geometric center operator `@@`: the center point of a `box` (corner midpoint),
/// `circle` (its center), `lseg` (midpoint), or `polygon` (vertex mean). A `NULL` or otherwise-shaped
/// operand yields `NULL`.
fn geom_center(value: &ast::Value) -> ast::Value {
    use crate::geometry::GeomVal;
    match value {
        ast::Value::Geometry(GeomVal::Box {
            high_x,
            high_y,
            low_x,
            low_y,
        }) => ast::Value::Geometry(crate::geometry::box_center(
            *high_x, *high_y, *low_x, *low_y,
        )),
        ast::Value::Geometry(GeomVal::Circle { cx, cy, .. }) => {
            ast::Value::Geometry(GeomVal::point(*cx, *cy))
        },
        ast::Value::Geometry(GeomVal::Lseg { x1, y1, x2, y2 }) => {
            ast::Value::Geometry(crate::geometry::lseg_center(*x1, *y1, *x2, *y2))
        },
        ast::Value::Geometry(GeomVal::Polygon { points }) => {
            crate::geometry::polygon_center(points).map_or(ast::Value::Null, ast::Value::Geometry)
        },
        _ => ast::Value::Null,
    }
}

fn to_f64(v: &ast::Value) -> f64 {
    match v {
        ast::Value::Int(i) => *i as f64,
        ast::Value::Float(f) => *f,
        ast::Value::Numeric(d) => d.to_f64(),
        _ => 0.0,
    }
}

fn to_i64(v: &ast::Value) -> Result<i64, Error> {
    match v {
        ast::Value::Int(i) => Ok(*i),
        // A NUMERIC whose integer part exceeds i64 must error, not silently become 0.
        // (Latent today: integer arithmetic only ever sees Int operands, since a NUMERIC operand
        // makes the result NUMERIC — but mask-to-zero would be a silent-wrong answer if reached.)
        ast::Value::Numeric(d) => d.to_i64().ok_or_else(|| {
            Error::ArgumentOutOfDomain(
                "NUMERIC value out of i64 range in integer arithmetic".to_owned(),
            )
        }),
        // The analyzer only routes integer operands here; anything else is a bug, not a silent zero.
        other => Err(Error::Internal(format!(
            "integer arithmetic on a non-integer value: {other:?}"
        ))),
    }
}

/// The elements of a `ts_rank` weights array as numbers, `None` for a `NULL` element.
fn rank_weights(array: &[ast::Value]) -> Result<Vec<Option<f64>>, Error> {
    array
        .iter()
        .map(|value| match value {
            ast::Value::Null => Ok(None),
            ast::Value::Float(f) => Ok(Some(*f)),
            #[allow(
                clippy::cast_precision_loss,
                reason = "a weight is a small number read as a real"
            )]
            ast::Value::Int(i) => Ok(Some(*i as f64)),
            ast::Value::Numeric(d) => Ok(Some(d.to_f64())),
            _ => Err(Error::Coded {
                message: "the weights of ts_rank must be numbers".to_owned(),
                sqlstate: "42804",
            }),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::eval;
    use crate::ast::{BinaryOp, UnaryOp, Value};
    use crate::error::Error;
    use crate::planner::{TypedExpr, TypedExprKind};
    use nusadb_core::ColumnType;

    const fn lit(value: Value, ty: ColumnType) -> TypedExpr {
        TypedExpr {
            kind: TypedExprKind::Literal(value),
            ty,
        }
    }
    const fn lit_int(i: i64) -> TypedExpr {
        lit(Value::Int(i), ColumnType::Int)
    }
    const fn lit_float(f: f64) -> TypedExpr {
        lit(Value::Float(f), ColumnType::Float)
    }
    const fn lit_bool(b: bool) -> TypedExpr {
        lit(Value::Bool(b), ColumnType::Bool)
    }
    const fn col(index: usize, ty: ColumnType) -> TypedExpr {
        TypedExpr {
            kind: TypedExprKind::Column(index),
            ty,
        }
    }
    fn bin(left: TypedExpr, op: BinaryOp, right: TypedExpr, ty: ColumnType) -> TypedExpr {
        TypedExpr {
            kind: TypedExprKind::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            },
            ty,
        }
    }
    fn unary(op: UnaryOp, inner: TypedExpr, ty: ColumnType) -> TypedExpr {
        TypedExpr {
            kind: TypedExprKind::Unary {
                op,
                expr: Box::new(inner),
            },
            ty,
        }
    }
    fn is_null(inner: TypedExpr, negated: bool) -> TypedExpr {
        TypedExpr {
            kind: TypedExprKind::IsNull {
                expr: Box::new(inner),
                negated,
            },
            ty: ColumnType::Bool,
        }
    }

    #[test]
    fn literal_passes_through() {
        let row = vec![];
        assert_eq!(eval(&lit_int(42), &row).unwrap(), Value::Int(42));
    }

    #[test]
    fn column_reads_from_row() {
        let row = vec![Value::Int(7), Value::Text("hi".to_owned())];
        assert_eq!(
            eval(&col(1, ColumnType::Text), &row).unwrap(),
            Value::Text("hi".to_owned()),
        );
    }

    #[test]
    fn integer_arithmetic() {
        let expr = bin(lit_int(6), BinaryOp::Plus, lit_int(7), ColumnType::Int);
        assert_eq!(eval(&expr, &vec![]).unwrap(), Value::Int(13));
    }

    #[test]
    fn array_containment_never_matches_a_null_element() {
        use super::containment_op;
        // Expected verdicts captured from the reference engine: a NULL is never contained, so its
        // presence on the contained side makes containment false.
        let arr = |v: Vec<Value>| Value::Array(v);
        let contains =
            |a: Vec<Value>, b: Vec<Value>| containment_op(BinaryOp::JsonContains, &arr(a), &arr(b));
        let contained_by = |a: Vec<Value>, b: Vec<Value>| {
            containment_op(BinaryOp::JsonContainedBy, &arr(a), &arr(b))
        };
        // ARRAY[1,NULL] @> ARRAY[NULL] -> false; ARRAY[NULL] <@ ARRAY[1,NULL] -> false.
        assert_eq!(
            contains(vec![Value::Int(1), Value::Null], vec![Value::Null]),
            Value::Bool(false)
        );
        assert_eq!(
            contained_by(vec![Value::Null], vec![Value::Int(1), Value::Null]),
            Value::Bool(false)
        );
        // A NULL on the contained side poisons an otherwise-matching set.
        assert_eq!(
            contains(
                vec![Value::Int(1), Value::Null],
                vec![Value::Int(1), Value::Null]
            ),
            Value::Bool(false)
        );
        // Non-NULL containment still works, and a NULL in the container is simply ignored.
        assert_eq!(
            contains(
                vec![Value::Int(1), Value::Int(2), Value::Int(3)],
                vec![Value::Int(2)]
            ),
            Value::Bool(true)
        );
        assert_eq!(
            contains(vec![Value::Int(1), Value::Null], vec![Value::Int(1)]),
            Value::Bool(true)
        );
    }

    #[test]
    fn integer_widens_to_float() {
        let expr = bin(
            lit_int(3),
            BinaryOp::Plus,
            lit_float(0.5),
            ColumnType::Float,
        );
        assert_eq!(eval(&expr, &vec![]).unwrap(), Value::Float(3.5));
    }

    #[test]
    fn string_concat_joins_text() {
        let expr = bin(
            lit(Value::Text("foo".to_owned()), ColumnType::Text),
            BinaryOp::Concat,
            lit(Value::Text("bar".to_owned()), ColumnType::Text),
            ColumnType::Text,
        );
        assert_eq!(
            eval(&expr, &vec![]).unwrap(),
            Value::Text("foobar".to_owned())
        );
    }

    #[test]
    fn string_concat_propagates_null() {
        let expr = bin(
            lit(Value::Text("x".to_owned()), ColumnType::Text),
            BinaryOp::Concat,
            lit(Value::Null, ColumnType::Text),
            ColumnType::Text,
        );
        assert_eq!(eval(&expr, &vec![]).unwrap(), Value::Null);
    }

    fn is_distinct(left: Value, right: Value, negated: bool) -> TypedExpr {
        TypedExpr {
            kind: TypedExprKind::IsDistinctFrom {
                left: Box::new(lit(left, ColumnType::Int)),
                right: Box::new(lit(right, ColumnType::Int)),
                negated,
            },
            ty: ColumnType::Bool,
        }
    }

    #[test]
    fn is_distinct_from_treats_null_as_value() {
        // distinct; equal; one NULL -> distinct; both NULL -> not distinct.
        assert_eq!(
            eval(&is_distinct(Value::Int(1), Value::Int(2), false), &vec![]).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval(&is_distinct(Value::Int(1), Value::Int(1), false), &vec![]).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            eval(&is_distinct(Value::Null, Value::Int(1), false), &vec![]).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval(&is_distinct(Value::Null, Value::Null, false), &vec![]).unwrap(),
            Value::Bool(false)
        );
        // Negated form is NULL-safe equality: both NULL -> true.
        assert_eq!(
            eval(&is_distinct(Value::Null, Value::Null, true), &vec![]).unwrap(),
            Value::Bool(true)
        );
    }

    fn is_bool(value: Value, truth: crate::ast::TruthValue, negated: bool) -> TypedExpr {
        TypedExpr {
            kind: TypedExprKind::IsBool {
                expr: Box::new(lit(value, ColumnType::Bool)),
                truth,
                negated,
            },
            ty: ColumnType::Bool,
        }
    }

    #[test]
    fn is_bool_three_valued() {
        use crate::ast::TruthValue::{False, True, Unknown};
        let run = |v: Value, t, n| eval(&is_bool(v, t, n), &vec![]).unwrap();
        assert_eq!(run(Value::Bool(true), True, false), Value::Bool(true));
        assert_eq!(run(Value::Bool(false), True, false), Value::Bool(false));
        assert_eq!(run(Value::Null, True, false), Value::Bool(false));
        // NULL is UNKNOWN.
        assert_eq!(run(Value::Null, Unknown, false), Value::Bool(true));
        assert_eq!(run(Value::Bool(false), False, false), Value::Bool(true));
        // Negated: NULL IS NOT TRUE -> true.
        assert_eq!(run(Value::Null, True, true), Value::Bool(true));
    }

    #[test]
    fn integer_division_by_zero_is_rejected() {
        let expr = bin(lit_int(1), BinaryOp::Divide, lit_int(0), ColumnType::Int);
        assert!(matches!(eval(&expr, &vec![]), Err(Error::DivisionByZero)));
    }

    #[test]
    fn float_division_by_zero_is_rejected() {
        let expr = bin(
            lit_int(1),
            BinaryOp::Divide,
            lit_float(0.0),
            ColumnType::Float,
        );
        assert!(matches!(eval(&expr, &vec![]), Err(Error::DivisionByZero)));
    }

    #[test]
    fn comparison_with_null_is_null() {
        let expr = bin(
            lit_int(1),
            BinaryOp::Eq,
            lit(Value::Null, ColumnType::Int),
            ColumnType::Bool,
        );
        assert_eq!(eval(&expr, &vec![]).unwrap(), Value::Null);
    }

    #[test]
    fn three_valued_and() {
        // FALSE AND NULL = FALSE
        let expr = bin(
            lit_bool(false),
            BinaryOp::And,
            lit(Value::Null, ColumnType::Bool),
            ColumnType::Bool,
        );
        assert_eq!(eval(&expr, &vec![]).unwrap(), Value::Bool(false));

        // TRUE AND NULL = NULL
        let expr = bin(
            lit_bool(true),
            BinaryOp::And,
            lit(Value::Null, ColumnType::Bool),
            ColumnType::Bool,
        );
        assert_eq!(eval(&expr, &vec![]).unwrap(), Value::Null);
    }

    #[test]
    fn three_valued_or() {
        // TRUE OR NULL = TRUE
        let expr = bin(
            lit_bool(true),
            BinaryOp::Or,
            lit(Value::Null, ColumnType::Bool),
            ColumnType::Bool,
        );
        assert_eq!(eval(&expr, &vec![]).unwrap(), Value::Bool(true));

        // FALSE OR NULL = NULL
        let expr = bin(
            lit_bool(false),
            BinaryOp::Or,
            lit(Value::Null, ColumnType::Bool),
            ColumnType::Bool,
        );
        assert_eq!(eval(&expr, &vec![]).unwrap(), Value::Null);
    }

    #[test]
    fn unary_not_and_negate() {
        assert_eq!(
            eval(
                &unary(UnaryOp::Not, lit_bool(true), ColumnType::Bool),
                &vec![]
            )
            .unwrap(),
            Value::Bool(false),
        );
        assert_eq!(
            eval(
                &unary(UnaryOp::Negate, lit_int(5), ColumnType::Int),
                &vec![]
            )
            .unwrap(),
            Value::Int(-5),
        );
        // Unary plus returns a numeric operand unchanged.
        assert_eq!(
            eval(&unary(UnaryOp::Plus, lit_int(5), ColumnType::Int), &vec![]).unwrap(),
            Value::Int(5),
        );
    }

    #[test]
    fn is_null_and_is_not_null() {
        let row = vec![Value::Null, Value::Int(1)];
        assert_eq!(
            eval(&is_null(col(0, ColumnType::Int), false), &row).unwrap(),
            Value::Bool(true),
        );
        assert_eq!(
            eval(&is_null(col(0, ColumnType::Int), true), &row).unwrap(),
            Value::Bool(false),
        );
        assert_eq!(
            eval(&is_null(col(1, ColumnType::Int), false), &row).unwrap(),
            Value::Bool(false),
        );
    }

    #[test]
    fn comparison_with_mixed_numerics() {
        // 3 < 3.5
        let expr = bin(lit_int(3), BinaryOp::Lt, lit_float(3.5), ColumnType::Bool);
        assert_eq!(eval(&expr, &vec![]).unwrap(), Value::Bool(true));
    }

    #[test]
    fn text_comparison() {
        let expr = bin(
            lit(Value::Text("alice".to_owned()), ColumnType::Text),
            BinaryOp::Eq,
            lit(Value::Text("alice".to_owned()), ColumnType::Text),
            ColumnType::Bool,
        );
        assert_eq!(eval(&expr, &vec![]).unwrap(), Value::Bool(true));
    }

    // ----- scalar string functions -----

    use crate::ast::ScalarFunc;

    fn scalar(func: ScalarFunc, args: Vec<TypedExpr>, ty: ColumnType) -> TypedExpr {
        TypedExpr {
            kind: TypedExprKind::ScalarFunction { func, args },
            ty,
        }
    }
    fn txt(s: &str) -> TypedExpr {
        lit(Value::Text(s.to_owned()), ColumnType::Text)
    }
    /// Evaluate a text-returning scalar function and unwrap the resulting `String`.
    fn run_text(func: ScalarFunc, args: Vec<TypedExpr>) -> Value {
        eval(&scalar(func, args, ColumnType::Text), &vec![]).unwrap()
    }

    #[test]
    fn to_char_numeric_digit_pictures_match_the_reference() {
        // Integer + fraction picture: digits fit exactly, fraction rounded/padded, leading sign space.
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![num("1234.5"), txt("9999.99")]),
            Value::Text(" 1234.50".to_owned())
        );
        // Leading `9` positions with no digit are suppressed to spaces (plus the sign column).
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![num("12"), txt("9999.99")]),
            Value::Text("   12.00".to_owned())
        );
        // A negative borrows the sign column, floating it next to the first digit.
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![num("-1234.5"), txt("9999.99")]),
            Value::Text("-1234.50".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![lit_int(485), txt("999")]),
            Value::Text(" 485".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![lit_int(485), txt("9999")]),
            Value::Text("  485".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![lit_int(-485), txt("9999")]),
            Value::Text(" -485".to_owned())
        );
        // A value `< 1` suppresses the whole integer part; the sign floats to the decimal point
        // (the canonical `to_char(-0.1, '99.99')` = `'  -.10'`).
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![num("0.5"), txt("9.99")]),
            Value::Text("  .50".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![num("-0.1"), txt("99.99")]),
            Value::Text("  -.10".to_owned())
        );
        // `0` picture positions are forced to a zero digit — from the leftmost `0` rightward, so
        // `0999` zero-fills the whole field while `9909` only fills from its third position.
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![lit_int(12), txt("0000")]),
            Value::Text(" 0012".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![lit_int(1), txt("0999")]),
            Value::Text(" 0001".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![lit_int(1), txt("9909")]),
            Value::Text("   01".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![lit_int(1), txt("9990")]),
            Value::Text("    1".to_owned())
        );
        // Zero shows a digit when the picture would otherwise render nothing at all, but keeps the
        // integer part blank when the fraction still prints.
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![lit_int(0), txt("9999")]),
            Value::Text("    0".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![lit_int(0), txt("9,999.99")]),
            Value::Text("      .00".to_owned())
        );
        // A value too wide for the integer positions renders as `#` fill.
        assert_eq!(
            run_text(ScalarFunc::ToChar, vec![lit_int(1234), txt("99")]),
            Value::Text(" ##".to_owned())
        );
        // An unsupported format character is rejected, never silently mis-formatted. `S` twice is
        // rejected too (matching the reference engine's "cannot use S twice").
        for bad in ["999PR", "999MI", "$999", "F999", "S9S9"] {
            assert!(
                eval(
                    &scalar(
                        ScalarFunc::ToChar,
                        vec![lit_int(5), txt(bad)],
                        ColumnType::Text
                    ),
                    &vec![]
                )
                .is_err(),
                "format `{bad}` should be rejected"
            );
        }
    }

    #[test]
    fn to_char_numeric_fill_mode_and_separators_match_the_reference() {
        // Every expectation here was read off a side-by-side run against the reference engine.
        let ch = |value: TypedExpr, fmt: &str| -> String {
            match run_text(ScalarFunc::ToChar, vec![value, txt(fmt)]) {
                Value::Text(s) => s,
                other => panic!("expected text, got {other:?}"),
            }
        };
        // --- FM: drop the reserved padding -----------------------------------
        assert_eq!(ch(num("1234.5"), "FM9999.00"), "1234.50");
        assert_eq!(ch(num("1234.5"), "fm9999.00"), "1234.50"); // case-insensitive
        assert_eq!(ch(num("-1234.5"), "FM9999.00"), "-1234.50");
        assert_eq!(ch(num("0.5"), "FM9999.00"), ".50");
        assert_eq!(ch(num("0.5"), "FM0999.00"), "0000.50");
        assert_eq!(ch(num("1234.5"), "FM9999"), "1235");
        // FM also trims the fraction's trailing zeros — but only in `9` positions.
        assert_eq!(ch(num("1.00"), "FM9999.99"), "1.");
        assert_eq!(ch(num("1.00"), "FM9999.09"), "1.0");
        assert_eq!(ch(num("1.10"), "FM9999.99"), "1.1");
        assert_eq!(ch(num("0.10"), "FM9999.99"), ".1");
        assert_eq!(ch(lit_int(0), "FM9999.99"), "0.");
        assert_eq!(ch(lit_int(0), "FM9999.00"), ".00");
        assert_eq!(ch(lit_int(0), "FM9999"), "0");
        // --- `,` / `G`: a group separator that prints only when a digit precedes it ---
        assert_eq!(ch(lit_int(12), "9,999"), "    12");
        assert_eq!(ch(lit_int(12), "FM9,999"), "12");
        assert_eq!(ch(lit_int(1234), "9,999"), " 1,234");
        assert_eq!(ch(lit_int(-12), "9,999"), "   -12");
        assert_eq!(ch(lit_int(123), "0,000"), " 0,123");
        assert_eq!(ch(lit_int(1_234_567), "9,999,999"), " 1,234,567");
        assert_eq!(ch(num("1234.5"), ",9999.00"), "  1234.50");
        assert_eq!(ch(num("1234.5"), "9999,.00"), " 1234,.50");
        assert_eq!(ch(num("1234567.891"), "9G999G999D99"), " 1,234,567.89");
        assert_eq!(ch(num("1234567.891"), "FM9G999G999D99"), "1,234,567.89");
        assert_eq!(ch(num("1234.5"), "FM9999G00"), "12,35");
        // --- `D`: the decimal point ------------------------------------------
        assert_eq!(ch(num("1234.5"), "9999D00"), " 1234.50");
        assert_eq!(ch(num("1.5"), "FM9D00"), "1.50");
        // --- overflow ---------------------------------------------------------
        assert_eq!(ch(lit_int(12345), "9,999"), " #,###");
        assert_eq!(ch(lit_int(12345), "FM9,999"), "#,###");
        assert_eq!(ch(num("12345.5"), "FM999.99"), "###.##");
        assert_eq!(ch(num("1234.5"), "99D99"), " ##.##");
        assert_eq!(ch(num("1234.5"), "G999D00"), "  ###.##");
        // A picture with no integer digit position can never hold the integer part.
        assert_eq!(ch(num("0.5"), ".99"), " .##");
        // A trailing decimal point with no fraction positions prints no point at all.
        assert_eq!(ch(num("1234.5"), "9999."), " 1235");
    }

    #[test]
    fn to_char_numeric_anchored_sign_matches_the_reference() {
        // Every expectation here was read off a side-by-side run against the reference engine.
        let ch = |value: TypedExpr, fmt: &str| -> String {
            match run_text(ScalarFunc::ToChar, vec![value, txt(fmt)]) {
                Value::Text(s) => s,
                other => panic!("expected text, got {other:?}"),
            }
        };
        // Leading `S`: an always-printed sign floating to just before the first digit.
        assert_eq!(ch(lit_int(123), "S999"), "+123");
        assert_eq!(ch(lit_int(-123), "S999"), "-123");
        assert_eq!(ch(lit_int(0), "S999"), "  +0");
        assert_eq!(ch(lit_int(5), "S9999"), "   +5");
        assert_eq!(ch(lit_int(-5), "S9999"), "   -5");
        assert_eq!(ch(num("12.34"), "S99.99"), "+12.34");
        assert_eq!(ch(num("-12.34"), "S99.99"), "-12.34");
        assert_eq!(ch(lit_int(-5), "S000"), "-005");
        assert_eq!(ch(lit_int(5), "S000"), "+005");
        assert_eq!(ch(lit_int(1234), "S9,999"), "+1,234");
        assert_eq!(ch(lit_int(-1234), "S9,999"), "-1,234");
        // Trailing `S`: an always-printed sign appended after the number (padding included).
        assert_eq!(ch(lit_int(123), "999S"), "123+");
        assert_eq!(ch(lit_int(-123), "999S"), "123-");
        assert_eq!(ch(lit_int(5), "999S"), "  5+");
        assert_eq!(ch(lit_int(-5), "9999S"), "   5-");
        assert_eq!(ch(lit_int(0), "999S"), "  0+");
        assert_eq!(ch(num("12.34"), "99.99S"), "12.34+");
        assert_eq!(ch(lit_int(1234), "9,999S"), "1,234+");
        // Fill mode with an anchored sign trims the blanks but keeps the sign adjacent.
        assert_eq!(ch(lit_int(5), "FMS999"), "+5");
        assert_eq!(ch(num("-12.3"), "FMS999.99"), "-12.3");
        assert_eq!(ch(num("-12.3"), "FM999.99S"), "12.3-");
        // Overflow: `#` fill, the anchored sign still on its side.
        assert_eq!(ch(lit_int(99999), "S999"), "+###");
        assert_eq!(ch(lit_int(99999), "999S"), "###+");
    }

    #[test]
    fn length_counts_characters_not_bytes() {
        // 'héllo' is 5 chars but 6 UTF-8 bytes — LENGTH is character-based.
        let v = eval(
            &scalar(ScalarFunc::Length, vec![txt("héllo")], ColumnType::Int),
            &vec![],
        )
        .unwrap();
        assert_eq!(v, Value::Int(5));
    }

    #[test]
    fn upper_lower_fold_case() {
        assert_eq!(
            run_text(ScalarFunc::Upper, vec![txt("MiXeD")]),
            Value::Text("MIXED".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::Lower, vec![txt("MiXeD")]),
            Value::Text("mixed".to_owned())
        );
    }

    #[test]
    fn substring_two_and_three_arg() {
        // 1-based: SUBSTRING('abcdef', 2) -> 'bcdef'; (.., 2, 3) -> 'bcd'.
        assert_eq!(
            run_text(ScalarFunc::Substring, vec![txt("abcdef"), lit_int(2)]),
            Value::Text("bcdef".to_owned())
        );
        assert_eq!(
            run_text(
                ScalarFunc::Substring,
                vec![txt("abcdef"), lit_int(2), lit_int(3)]
            ),
            Value::Text("bcd".to_owned())
        );
    }

    #[test]
    fn substring_clips_start_before_one_but_window_still_counts() {
        // SUBSTRING('abcdef' FROM -2 FOR 5): window [-2, 3) clips to positions 1..2 -> 'ab'.
        assert_eq!(
            run_text(
                ScalarFunc::Substring,
                vec![txt("abcdef"), lit_int(-2), lit_int(5)]
            ),
            Value::Text("ab".to_owned())
        );
        // Zero-length / past-end windows yield the empty string.
        assert_eq!(
            run_text(
                ScalarFunc::Substring,
                vec![txt("abc"), lit_int(2), lit_int(0)]
            ),
            Value::Text(String::new())
        );
        assert_eq!(
            run_text(ScalarFunc::Substring, vec![txt("abc"), lit_int(9)]),
            Value::Text(String::new())
        );
    }

    #[test]
    fn substring_negative_length_is_rejected() {
        let r = eval(
            &scalar(
                ScalarFunc::Substring,
                vec![txt("abc"), lit_int(1), lit_int(-1)],
                ColumnType::Text,
            ),
            &vec![],
        );
        assert!(matches!(r, Err(Error::InvalidParameterValue(_))));
    }

    #[test]
    fn replace_all_occurrences_and_empty_from() {
        assert_eq!(
            run_text(ScalarFunc::Replace, vec![txt("a.b.c"), txt("."), txt("-")]),
            Value::Text("a-b-c".to_owned())
        );
        // Empty search string leaves the input unchanged (not char-by-char insertion).
        assert_eq!(
            run_text(ScalarFunc::Replace, vec![txt("abc"), txt(""), txt("x")]),
            Value::Text("abc".to_owned())
        );
    }

    #[test]
    fn position_is_one_based_with_zero_for_absent() {
        let pos = |sub, hay| {
            eval(
                &scalar(
                    ScalarFunc::Position,
                    vec![txt(sub), txt(hay)],
                    ColumnType::Int,
                ),
                &vec![],
            )
            .unwrap()
        };
        assert_eq!(pos("cd", "abcde"), Value::Int(3));
        assert_eq!(pos("zz", "abcde"), Value::Int(0));
        assert_eq!(pos("", "abc"), Value::Int(1)); // empty needle matches at 1
    }

    /// A value past the size limit of one value is refused before it is made: nothing of the
    /// requested size is allocated here.
    #[test]
    fn a_value_past_the_size_limit_is_refused_before_it_is_made() {
        let refused = |func, args| {
            let err = eval(&scalar(func, args, ColumnType::Text), &vec![]).unwrap_err();
            assert_eq!(err.sqlstate(), "54000", "{err}");
        };
        refused(ScalarFunc::Repeat, vec![txt("ab"), lit_int(600_000_000)]);
        refused(ScalarFunc::Lpad, vec![txt("x"), lit_int(2_000_000_000)]);
        refused(
            ScalarFunc::Rpad,
            vec![txt("x"), lit_int(600_000_000), txt("\u{e9}\u{e9}")],
        );
        assert!(super::within_value_limit(crate::composite::MAX_TEXT).is_ok());
        assert!(super::within_value_limit(crate::composite::MAX_TEXT + 1).is_err());
        // Text in a JSON document is counted as the string it becomes there, escapes and all.
        for text in [
            "",
            "plain",
            "a \"quoted\" \\ path",
            "tab\tline\nfeed\r",
            "\u{1}\u{1f}\u{8}\u{c}",
            "\u{e9}\u{7f}",
        ] {
            assert_eq!(
                super::json_string_len(text),
                serde_json::to_string(text).unwrap().len(),
                "{text:?}"
            );
        }
        assert_eq!(
            run_text(ScalarFunc::Repeat, vec![txt("ab"), lit_int(3)]),
            Value::Text("ababab".to_owned())
        );
        // A JSON document read whole is counted by the tree it is read into: a long string about
        // its text, an array of small numbers far more than its text.
        let string = serde_json::to_string(&"x".repeat(200_000)).unwrap();
        let tree = crate::json::tree_size(&string);
        assert!((200_000..200_100).contains(&tree.bytes), "{tree:?}");
        let numbers = serde_json::to_string(&vec![1; 100_000]).unwrap();
        let tree = crate::json::tree_size(&numbers);
        assert!(tree.bytes >= 100_000 * 64, "{tree:?}");
        assert_eq!(tree.members, 100_000);
    }

    /// A document read element by element, as the readers that need only part of it do once its whole
    /// tree would pass the statement's share, answers exactly as the same reader over the whole.
    #[test]
    fn a_document_read_by_items_answers_as_read_whole() {
        let docs: Vec<String> = [
            r#"[{"a":1,"b":2},{"a":3,"b":[4,5]},{"a":"x,y]}","c":null},7,"s\"t",true,null,[],{}]"#,
            r#"{"a":1,"bb":{"x":[1,2,{"y":"]"}]},"c":"q\\\"","dd":null,"e":[1,"two",3.5],"":0}"#,
            r"[1,2,3,4]",
            r"[]",
            r"{}",
            r#"[[1,[2]],[[3]],"[4]",{"k":"v"}]"#,
            r#"{"k":"v","k2":{"k":"v"},"n":-1.25e2}"#,
            "\"scalar\"",
            "42",
        ]
        .iter()
        .map(|d| crate::json::canonicalize(d).unwrap())
        .collect();
        let keys = [
            "a", "bb", "c", "dd", "e", "", "k", "k2", "n", "missing", "x,y]}", "two", "v",
        ];
        let indexes = [0, 1, 2, 3, 7, 8, 9, 100, -1, -2, -9, -10];
        let contained: Vec<String> = [
            r#"[{"a":1}]"#,
            r#"[{"b":[4]}]"#,
            r"[7,true]",
            r"[[]]",
            r#"{"a":1}"#,
            r#"{"bb":{"x":[1]}}"#,
            r#"{"e":["two"]}"#,
            r#"{"missing":1}"#,
            r"7",
            r#""s\"t""#,
            r"[]",
            r"{}",
            r"[1,4]",
            r"[[1]]",
            r#"{"k2":{"k":"v"}}"#,
        ]
        .iter()
        .map(|d| crate::json::canonicalize(d).unwrap())
        .collect();
        for doc in &docs {
            answers_alike(doc, &keys, &indexes, &contained);
        }
    }

    /// Every reader of `doc` read by items answers as when it reads the whole.
    fn answers_alike(doc: &str, keys: &[&str], indexes: &[i64], contained: &[String]) {
        use super::{
            contains_by_items, elements_by_items, function_by_items, json_op, keys_by_items,
            members_by_items, read_by_items,
        };
        let json = Value::Json(doc.to_owned());
        for op in [BinaryOp::JsonGet, BinaryOp::JsonGetText] {
            for &key in keys {
                let right = Value::Text(key.to_owned());
                if let Some(read) = read_by_items(op, &json, &right) {
                    assert_eq!(
                        read.unwrap(),
                        json_op(op, &json, &right),
                        "{doc} {op:?} {key}"
                    );
                }
            }
            for &index in indexes {
                let right = Value::Int(index);
                if let Some(read) = read_by_items(op, &json, &right) {
                    assert_eq!(
                        read.unwrap(),
                        json_op(op, &json, &right),
                        "{doc} {op:?} {index}"
                    );
                }
            }
        }
        for &key in keys {
            let right = Value::Text(key.to_owned());
            if let Some(read) = read_by_items(BinaryOp::JsonExists, &json, &right) {
                assert_eq!(
                    read.unwrap(),
                    Value::Bool(crate::json::has_key(doc, key)),
                    "{doc} ? {key}"
                );
            }
        }
        for want in contained {
            let read = contains_by_items(doc, want).unwrap();
            let whole = crate::json::contains(doc, want).map_or(Value::Null, Value::Bool);
            if crate::json::items(doc).is_some() {
                assert_eq!(read, whole, "{doc} @> {want}");
            }
        }
        for func in [ScalarFunc::JsonArrayLength, ScalarFunc::JsonTypeof] {
            if let Some(read) = function_by_items(func, std::slice::from_ref(&json)) {
                let whole = if func == ScalarFunc::JsonArrayLength {
                    crate::json::array_length(doc).map_or(Value::Null, Value::Int)
                } else {
                    crate::json::type_name(doc).map_or(Value::Null, |t| Value::Text(t.to_owned()))
                };
                assert_eq!(read.unwrap(), whole, "{doc} {func:?}");
            }
        }
        let elements = crate::json::array_elements(doc).unwrap_or_default();
        assert_eq!(
            elements_by_items(doc, false).unwrap(),
            elements.into_iter().map(Value::Json).collect::<Vec<_>>(),
            "{doc}"
        );
        let texts = crate::json::array_elements_text(doc).unwrap_or_default();
        assert_eq!(
            elements_by_items(doc, true).unwrap(),
            texts
                .into_iter()
                .map(|t| t.map_or(Value::Null, Value::Text))
                .collect::<Vec<_>>(),
            "{doc}"
        );
        let keys_whole = crate::json::object_keys(doc).unwrap_or_default();
        assert_eq!(
            keys_by_items(doc),
            keys_whole.into_iter().map(Value::Text).collect::<Vec<_>>(),
            "{doc}"
        );
        let each = crate::json::each(doc).map(|pairs| {
            pairs
                .into_iter()
                .map(|(k, v)| (Value::Text(k), Value::Json(v)))
                .collect::<Vec<_>>()
        });
        assert_eq!(members_by_items(doc, false).unwrap(), each, "{doc}");
        let each_text = crate::json::each_text(doc).map(|pairs| {
            pairs
                .into_iter()
                .map(|(k, v)| (Value::Text(k), v.map_or(Value::Null, Value::Text)))
                .collect::<Vec<_>>()
        });
        assert_eq!(members_by_items(doc, true).unwrap(), each_text, "{doc}");
    }

    /// `array_cat` reads a NULL operand as an empty array: the other array is the result.
    #[test]
    fn array_cat_reads_a_null_operand_as_an_empty_array() {
        let ty = ColumnType::Array(nusadb_core::engine::ArrayElem::Int);
        let array = |items: &[i64]| {
            lit(
                Value::Array(items.iter().map(|&i| Value::Int(i)).collect()),
                ty,
            )
        };
        let cat = |a, b| eval(&scalar(ScalarFunc::ArrayCat, vec![a, b], ty), &vec![]).unwrap();
        assert_eq!(
            cat(array(&[1, 2]), lit(Value::Null, ty)),
            Value::Array(vec![Value::Int(1), Value::Int(2)])
        );
        assert_eq!(
            cat(lit(Value::Null, ty), array(&[3])),
            Value::Array(vec![Value::Int(3)])
        );
        assert_eq!(
            cat(array(&[4]), array(&[5])),
            Value::Array(vec![Value::Int(4), Value::Int(5)])
        );
        assert_eq!(cat(lit(Value::Null, ty), lit(Value::Null, ty)), Value::Null);
    }

    #[test]
    fn lpad_rpad_pad_truncate_and_cycle_fill() {
        // Pad to width with default space; cycle a multi-char fill; truncate when too long.
        assert_eq!(
            run_text(ScalarFunc::Lpad, vec![txt("ab"), lit_int(5)]),
            Value::Text("   ab".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::Rpad, vec![txt("ab"), lit_int(5)]),
            Value::Text("ab   ".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::Lpad, vec![txt("ab"), lit_int(5), txt("xy")]),
            Value::Text("xyxab".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::Rpad, vec![txt("abcdef"), lit_int(3)]),
            Value::Text("abc".to_owned())
        );
        // Empty fill cannot extend; returns the (untruncated, since shorter) input.
        assert_eq!(
            run_text(ScalarFunc::Lpad, vec![txt("ab"), lit_int(5), txt("")]),
            Value::Text("ab".to_owned())
        );
    }

    #[test]
    fn trim_default_whitespace_and_custom_set() {
        assert_eq!(
            run_text(ScalarFunc::BTrim, vec![txt("  hi  ")]),
            Value::Text("hi".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::LTrim, vec![txt("  hi  ")]),
            Value::Text("hi  ".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::RTrim, vec![txt("  hi  ")]),
            Value::Text("  hi".to_owned())
        );
        // Custom trim set: strip any of the listed characters from the relevant side.
        assert_eq!(
            run_text(ScalarFunc::BTrim, vec![txt("xxhixx"), txt("x")]),
            Value::Text("hi".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::LTrim, vec![txt("xyxhi"), txt("xy")]),
            Value::Text("hi".to_owned())
        );
    }

    #[test]
    fn trim_default_strips_only_ascii_space() {
        // With no explicit character set the reference engine strips only the ASCII space (0x20);
        // tabs and newlines are kept.
        assert_eq!(
            run_text(ScalarFunc::BTrim, vec![txt("\t \n abc \t\n")]),
            Value::Text("\t \n abc \t\n".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::LTrim, vec![txt("\t abc")]),
            Value::Text("\t abc".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::RTrim, vec![txt("abc \t")]),
            Value::Text("abc \t".to_owned())
        );
        // A leading/trailing run of plain spaces is still stripped.
        assert_eq!(
            run_text(ScalarFunc::BTrim, vec![txt("   abc   ")]),
            Value::Text("abc".to_owned())
        );
    }

    #[test]
    fn chr_zero_is_rejected() {
        // The NUL code point is an error (a NUL byte cannot live in TEXT), not a `"\0"` string.
        assert!(matches!(
            try_scalar(ScalarFunc::Chr, vec![lit_int(0)], ColumnType::Text),
            Err(Error::InvalidParameterValue(_))
        ));
        // Other code points are unaffected.
        assert_eq!(
            run_text(ScalarFunc::Chr, vec![lit_int(65)]),
            Value::Text("A".to_owned())
        );
    }

    #[test]
    fn quote_ident_quotes_reserved_words() {
        use super::quote_ident;
        // Reserved keywords are quoted even though they match the safe identifier pattern.
        for word in [
            "select", "from", "table", "order", "group", "where", "user", "check",
        ] {
            assert_eq!(quote_ident(word), format!("\"{word}\""));
        }
        // Unreserved words and plain identifiers stay unquoted.
        assert_eq!(quote_ident("name"), "name");
        assert_eq!(quote_ident("value"), "value");
        assert_eq!(quote_ident("foo123"), "foo123");
        // A non-lowercase / non-identifier string is quoted (with embedded quotes doubled).
        assert_eq!(quote_ident("NAME"), "\"NAME\"");
        assert_eq!(quote_ident("a b"), "\"a b\"");
        assert_eq!(quote_ident("1abc"), "\"1abc\"");
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn to_hex_dispatches_on_integer_width() {
        let to_hex = |v: i64, ty: ColumnType| {
            eval(
                &scalar(
                    ScalarFunc::ToHex,
                    vec![lit(Value::Int(v), ty)],
                    ColumnType::Text,
                ),
                &vec![],
            )
            .unwrap()
        };
        // int4 masks to 32 bits; int8 uses all 64 bits.
        assert_eq!(
            to_hex(-1, ColumnType::Int),
            Value::Text("ffffffff".to_owned())
        );
        assert_eq!(
            to_hex(-1, ColumnType::BigInt),
            Value::Text("ffffffffffffffff".to_owned())
        );
        assert_eq!(
            to_hex(-256, ColumnType::Int),
            Value::Text("ffffff00".to_owned())
        );
        assert_eq!(to_hex(255, ColumnType::Int), Value::Text("ff".to_owned()));
        // int2 (smallint) also renders as the 32-bit form.
        assert_eq!(
            to_hex(-1, ColumnType::SmallInt),
            Value::Text("ffffffff".to_owned())
        );
    }

    #[test]
    fn encode_escape_matches_reference_rule() {
        use super::{decode_bytea, encode_bytea};
        // Only NUL and high-bit bytes are octal-escaped; backslash doubles; everything else is raw.
        let bytes: Vec<u8> = vec![
            0x00, 0x01, 0x09, 0x1f, 0x20, 0x7e, 0x7f, 0x80, 0x81, 0xff, 0x5c,
        ];
        let escaped = encode_bytea(&bytes, "escape").expect("encode");
        assert_eq!(
            escaped,
            "\\000\u{01}\u{09}\u{1f} ~\u{7f}\\200\\201\\377\\\\"
        );
        // The round-trip through DECODE reproduces the original bytes.
        assert_eq!(decode_bytea(&escaped, "escape").expect("decode"), bytes);
    }

    #[test]
    fn string_to_array_delimiter_is_not_null_strict() {
        let sta = |s: TypedExpr, d: TypedExpr| {
            eval(
                &scalar(
                    ScalarFunc::StringToArray,
                    vec![s, d],
                    ColumnType::Array(nusadb_core::engine::ArrayElem::Text),
                ),
                &vec![],
            )
            .unwrap()
        };
        let text_arr = |items: &[&str]| {
            Value::Array(items.iter().map(|s| Value::Text((*s).to_owned())).collect())
        };
        // NULL delimiter → split into individual characters.
        assert_eq!(sta(txt("abc"), null_text()), text_arr(&["a", "b", "c"]));
        assert_eq!(sta(txt("a,b"), null_text()), text_arr(&["a", ",", "b"]));
        // Empty delimiter → the whole string as a single element.
        assert_eq!(sta(txt("abc"), txt("")), text_arr(&["abc"]));
        // Ordinary delimiter still splits.
        assert_eq!(sta(txt("a,b,c"), txt(",")), text_arr(&["a", "b", "c"]));
        // A NULL input string yields NULL; an empty input yields an empty array (any delimiter).
        assert_eq!(sta(null_text(), txt(",")), Value::Null);
        assert_eq!(sta(txt(""), txt(",")), text_arr(&[]));
        assert_eq!(sta(txt(""), null_text()), text_arr(&[]));
    }

    #[test]
    fn scalar_function_propagates_null() {
        // Any NULL argument yields NULL (all functions are NULL-strict).
        assert_eq!(
            run_text(ScalarFunc::Upper, vec![lit(Value::Null, ColumnType::Text)]),
            Value::Null
        );
        assert_eq!(
            run_text(
                ScalarFunc::Substring,
                vec![txt("abc"), lit(Value::Null, ColumnType::Int)]
            ),
            Value::Null
        );
    }

    // ----- string functions -----

    fn null_text() -> TypedExpr {
        lit(Value::Null, ColumnType::Text)
    }

    #[test]
    fn concat_joins_and_skips_null() {
        assert_eq!(
            run_text(ScalarFunc::Concat, vec![txt("a"), txt("b"), txt("c")]),
            Value::Text("abc".to_owned())
        );
        // NULL arguments contribute nothing (not NULL-strict).
        assert_eq!(
            run_text(ScalarFunc::Concat, vec![txt("a"), null_text(), txt("c")]),
            Value::Text("ac".to_owned())
        );
        // All-NULL yields the empty string, never NULL.
        assert_eq!(
            run_text(ScalarFunc::Concat, vec![null_text(), null_text()]),
            Value::Text(String::new())
        );
    }

    #[test]
    fn concat_ws_joins_with_separator_and_skips_null() {
        assert_eq!(
            run_text(
                ScalarFunc::ConcatWs,
                vec![txt("-"), txt("a"), txt("b"), txt("c")]
            ),
            Value::Text("a-b-c".to_owned())
        );
        // NULL data args are skipped (no doubled separator).
        assert_eq!(
            run_text(
                ScalarFunc::ConcatWs,
                vec![txt("-"), txt("a"), null_text(), txt("c")]
            ),
            Value::Text("a-c".to_owned())
        );
        // A NULL separator makes the whole call NULL.
        assert_eq!(
            run_text(ScalarFunc::ConcatWs, vec![null_text(), txt("a"), txt("b")]),
            Value::Null
        );
    }

    #[test]
    fn left_right_handle_negative_and_overflow() {
        assert_eq!(
            run_text(ScalarFunc::Left, vec![txt("abcdef"), lit_int(3)]),
            Value::Text("abc".to_owned())
        );
        // Negative n drops the last |n| characters.
        assert_eq!(
            run_text(ScalarFunc::Left, vec![txt("abcdef"), lit_int(-2)]),
            Value::Text("abcd".to_owned())
        );
        // n beyond the length returns the whole string.
        assert_eq!(
            run_text(ScalarFunc::Left, vec![txt("ab"), lit_int(9)]),
            Value::Text("ab".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::Left, vec![txt("abc"), lit_int(0)]),
            Value::Text(String::new())
        );

        assert_eq!(
            run_text(ScalarFunc::Right, vec![txt("abcdef"), lit_int(2)]),
            Value::Text("ef".to_owned())
        );
        // Negative n drops the first |n| characters.
        assert_eq!(
            run_text(ScalarFunc::Right, vec![txt("abcdef"), lit_int(-2)]),
            Value::Text("cdef".to_owned())
        );
        assert_eq!(
            run_text(ScalarFunc::Right, vec![txt("ab"), lit_int(9)]),
            Value::Text("ab".to_owned())
        );
    }

    #[test]
    fn split_part_is_one_based_with_empty_out_of_range() {
        let sp = |s, d, n| run_text(ScalarFunc::SplitPart, vec![txt(s), txt(d), lit_int(n)]);
        assert_eq!(sp("a,b,c", ",", 2), Value::Text("b".to_owned()));
        assert_eq!(sp("a,b,c", ",", 1), Value::Text("a".to_owned()));
        assert_eq!(sp("a,b,c", ",", 9), Value::Text(String::new())); // out of range
        assert_eq!(sp("a##b", "##", 2), Value::Text("b".to_owned())); // multi-char delim
        // A negative field position counts from the end (the reference engine): `-1` is the last
        // field, `-2` the second-to-last, and out-of-range still yields the empty string.
        assert_eq!(sp("a,b,c", ",", -1), Value::Text("c".to_owned()));
        assert_eq!(sp("a,b,c", ",", -2), Value::Text("b".to_owned()));
        assert_eq!(sp("a,b,c", ",", -3), Value::Text("a".to_owned()));
        assert_eq!(sp("a,b,c", ",", -4), Value::Text(String::new()));
        // An empty delimiter treats the whole string as the single field 1 / -1.
        assert_eq!(sp("abc", "", 1), Value::Text("abc".to_owned()));
        assert_eq!(sp("abc", "", -1), Value::Text("abc".to_owned()));
        // Field position 0 is an error ("field position must not be zero").
        assert!(matches!(
            try_scalar(
                ScalarFunc::SplitPart,
                vec![txt("a,b,c"), txt(","), lit_int(0)],
                ColumnType::Text,
            ),
            Err(Error::InvalidParameterValue(_))
        ));
    }

    #[test]
    fn reverse_is_character_based() {
        assert_eq!(
            run_text(ScalarFunc::Reverse, vec![txt("abc")]),
            Value::Text("cba".to_owned())
        );
        // Reverses by characters, not bytes (é stays intact).
        assert_eq!(
            run_text(ScalarFunc::Reverse, vec![txt("héllo")]),
            Value::Text("olléh".to_owned())
        );
    }

    // ----- regex functions -----

    /// Evaluate a scalar function, returning the `Result` (for error cases).
    fn try_scalar(func: ScalarFunc, args: Vec<TypedExpr>, ty: ColumnType) -> Result<Value, Error> {
        eval(&scalar(func, args, ty), &vec![])
    }

    #[test]
    fn regexp_replace_first_match_global_and_backrefs() {
        // First match only by default.
        assert_eq!(
            run_text(
                ScalarFunc::RegexpReplace,
                vec![txt("foo bar foo"), txt("foo"), txt("X")]
            ),
            Value::Text("X bar foo".to_owned())
        );
        // Global flag replaces all.
        assert_eq!(
            run_text(
                ScalarFunc::RegexpReplace,
                vec![txt("foo bar foo"), txt("foo"), txt("X"), txt("g")]
            ),
            Value::Text("X bar X".to_owned())
        );
        // Standard \N backreferences reorder capture groups.
        assert_eq!(
            run_text(
                ScalarFunc::RegexpReplace,
                vec![
                    txt("2024-01-15"),
                    txt(r"(\d+)-(\d+)-(\d+)"),
                    txt(r"\3/\2/\1")
                ]
            ),
            Value::Text("15/01/2024".to_owned())
        );
        // Case-insensitive flag.
        assert_eq!(
            run_text(
                ScalarFunc::RegexpReplace,
                vec![txt("Hello"), txt("hello"), txt("hi"), txt("i")]
            ),
            Value::Text("hi".to_owned())
        );
    }

    #[test]
    fn regexp_replace_rejects_bad_pattern_and_flag() {
        // Malformed pattern → InvalidRegex.
        assert!(matches!(
            try_scalar(
                ScalarFunc::RegexpReplace,
                vec![txt("x"), txt("("), txt("y")],
                ColumnType::Text
            ),
            Err(Error::InvalidRegex(_))
        ));
        // Unsupported flag character → InvalidRegex.
        assert!(matches!(
            try_scalar(
                ScalarFunc::RegexpReplace,
                vec![txt("x"), txt("x"), txt("y"), txt("z")],
                ColumnType::Text
            ),
            Err(Error::InvalidRegex(_))
        ));
    }

    #[test]
    fn regexp_match_returns_groups_or_whole_match_or_null() {
        // No groups → array with the whole match.
        assert_eq!(
            try_scalar(
                ScalarFunc::RegexpMatch,
                vec![txt("abc123"), txt("[a-z]+")],
                ColumnType::Array(nusadb_core::engine::ArrayElem::Text)
            )
            .unwrap(),
            Value::Array(vec![Value::Text("abc".to_owned())])
        );
        // Capture groups → array of the captured substrings.
        assert_eq!(
            try_scalar(
                ScalarFunc::RegexpMatch,
                vec![txt("2024-01"), txt(r"(\d+)-(\d+)")],
                ColumnType::Array(nusadb_core::engine::ArrayElem::Text)
            )
            .unwrap(),
            Value::Array(vec![
                Value::Text("2024".to_owned()),
                Value::Text("01".to_owned())
            ])
        );
        // No match → NULL.
        assert_eq!(
            try_scalar(
                ScalarFunc::RegexpMatch,
                vec![txt("abc"), txt(r"\d+")],
                ColumnType::Array(nusadb_core::engine::ArrayElem::Text)
            )
            .unwrap(),
            Value::Null
        );
    }

    // ----- niladic clock functions -----

    #[test]
    fn now_returns_a_timestamptz() {
        let _clock = super::super::clock::enter_statement(nusadb_core::TxnId(1));
        let v = eval(
            &scalar(ScalarFunc::Now, vec![], ColumnType::TimestampTz),
            &vec![],
        )
        .unwrap();
        let Value::TimestampTz(micros) = v else {
            panic!("expected TimestampTz, got {v:?}");
        };
        // Well past the epoch and not absurdly far in the future (sanity, not a flaky exact match).
        assert!(micros > 1_577_836_800_000_000); // 2020-01-01
    }

    #[test]
    fn clock_functions_are_statement_stable() {
        // After pinning the statement clock, repeated reads — and the date/time split — must all
        // agree on one instant (SQL statement stability). Pin the default UTC zone: another test
        // on this thread may have left a non-zero session-zone pin behind.
        super::super::session_ctx::pin_statement_timezone(None);
        let _clock = super::super::clock::enter_statement(nusadb_core::TxnId(1));
        let now1 = eval(
            &scalar(ScalarFunc::Now, vec![], ColumnType::TimestampTz),
            &vec![],
        )
        .unwrap();
        let now2 = eval(
            &scalar(
                ScalarFunc::CurrentTimestamp,
                vec![],
                ColumnType::TimestampTz,
            ),
            &vec![],
        )
        .unwrap();
        assert_eq!(now1, now2);

        let Value::TimestampTz(micros) = now1 else {
            panic!("expected TimestampTz");
        };
        let date = eval(
            &scalar(ScalarFunc::CurrentDate, vec![], ColumnType::Date),
            &vec![],
        )
        .unwrap();
        let time = eval(
            &scalar(ScalarFunc::CurrentTime, vec![], ColumnType::TimeTz),
            &vec![],
        )
        .unwrap();
        // The date and time are the floor-div / mod-euclid split of the same instant.
        let micros_per_day = super::super::clock::MICROS_PER_DAY;
        assert_eq!(
            date,
            Value::Date(i32::try_from(micros.div_euclid(micros_per_day)).unwrap())
        );
        // CURRENT_TIME is a `timetz` carrying the session zone (UTC here).
        assert_eq!(
            time,
            Value::TimeTz(crate::temporal::pack_timetz(
                micros.rem_euclid(micros_per_day),
                0
            ))
        );
    }

    // ----- math functions -----

    fn numv(s: &str) -> Value {
        Value::Numeric(crate::numeric::Decimal::parse(s).unwrap())
    }
    fn num(s: &str) -> TypedExpr {
        lit(
            numv(s),
            ColumnType::Numeric {
                precision: 0,
                scale: 0,
            },
        )
    }
    /// Evaluate a math function over already-typed literal args (result ty is irrelevant to eval).
    fn math(func: ScalarFunc, args: Vec<TypedExpr>) -> Value {
        eval(&scalar(func, args, ColumnType::Float), &vec![]).unwrap()
    }
    fn approx(v: Value, want: f64) {
        match v {
            Value::Float(got) => assert!((got - want).abs() < 1e-9, "got {got}, want {want}"),
            other => panic!("expected Float, got {other:?}"),
        }
    }

    #[test]
    fn abs_sign_preserve_numeric_type() {
        assert_eq!(math(ScalarFunc::Abs, vec![lit_int(-5)]), Value::Int(5));
        assert_eq!(
            math(ScalarFunc::Abs, vec![lit_float(-2.5)]),
            Value::Float(2.5)
        );
        assert_eq!(math(ScalarFunc::Abs, vec![num("-1.50")]), numv("1.50"));
        // SIGN: type-preserving; SIGN(0.0) is 0.0, not f64::signum's 1.0.
        assert_eq!(math(ScalarFunc::Sign, vec![lit_int(-3)]), Value::Int(-1));
        assert_eq!(
            math(ScalarFunc::Sign, vec![lit_float(0.0)]),
            Value::Float(0.0)
        );
        assert_eq!(
            math(ScalarFunc::Sign, vec![lit_float(2.5)]),
            Value::Float(1.0)
        );
    }

    #[test]
    fn ceil_floor_round_int_float_numeric() {
        // INT is returned unchanged; FLOAT uses libm; NUMERIC is exact.
        assert_eq!(math(ScalarFunc::Ceil, vec![lit_int(4)]), Value::Int(4));
        assert_eq!(
            math(ScalarFunc::Ceil, vec![lit_float(2.1)]),
            Value::Float(3.0)
        );
        assert_eq!(
            math(ScalarFunc::Floor, vec![lit_float(2.9)]),
            Value::Float(2.0)
        );
        // NUMERIC ceil toward +inf, floor toward -inf.
        assert_eq!(math(ScalarFunc::Ceil, vec![num("2.10")]), numv("3"));
        assert_eq!(math(ScalarFunc::Floor, vec![num("-2.10")]), numv("-3"));
        // ROUND: default 0 places, and to d places.
        assert_eq!(
            math(ScalarFunc::Round, vec![lit_float(2.567)]),
            Value::Float(3.0)
        );
        assert_eq!(
            math(ScalarFunc::Round, vec![lit_float(2.567), lit_int(2)]),
            Value::Float(2.57)
        );
        assert_eq!(
            math(ScalarFunc::Round, vec![num("2.567"), lit_int(2)]),
            numv("2.57")
        );
    }

    #[test]
    fn mod_preserves_type_and_rejects_zero() {
        assert_eq!(
            math(ScalarFunc::Mod, vec![lit_int(7), lit_int(3)]),
            Value::Int(1)
        );
        assert_eq!(
            math(ScalarFunc::Mod, vec![lit_float(7.5), lit_float(2.0)]),
            Value::Float(1.5)
        );
        assert_eq!(
            math(ScalarFunc::Mod, vec![num("7.5"), num("2")]),
            numv("1.5")
        );
        assert!(matches!(
            eval(
                &scalar(
                    ScalarFunc::Mod,
                    vec![lit_int(7), lit_int(0)],
                    ColumnType::Int
                ),
                &vec![]
            ),
            Err(Error::DivisionByZero)
        ));
    }

    #[test]
    fn power_sqrt_trig_are_float_and_log_is_numeric() {
        assert_eq!(
            math(ScalarFunc::Power, vec![lit_int(2), lit_int(10)]),
            Value::Float(1024.0)
        );
        assert_eq!(math(ScalarFunc::Sqrt, vec![lit_int(9)]), Value::Float(3.0));
        approx(math(ScalarFunc::Exp, vec![lit_int(0)]), 1.0);
        // LN/LOG of an integer are exact NUMERIC (a float argument keeps the f64 form).
        assert_eq!(
            math(ScalarFunc::Ln, vec![lit_int(1)]),
            numv("0.0000000000000000")
        );
        assert_eq!(
            math(ScalarFunc::Log, vec![lit_int(1000)]), // log10
            numv("3.0000000000000000")
        );
        assert_eq!(
            math(ScalarFunc::Log, vec![lit_int(2), lit_int(8)]), // base-2 of 8
            numv("3.0000000000000000")
        );
        approx(math(ScalarFunc::Ln, vec![lit_float(1.0)]), 0.0); // float arg stays float
        approx(math(ScalarFunc::Sin, vec![lit_float(0.0)]), 0.0);
        approx(math(ScalarFunc::Cos, vec![lit_float(0.0)]), 1.0);
        approx(
            math(ScalarFunc::Atan2, vec![lit_float(1.0), lit_float(1.0)]),
            std::f64::consts::FRAC_PI_4,
        );
    }

    #[test]
    fn math_propagates_null() {
        assert_eq!(
            math(ScalarFunc::Abs, vec![lit(Value::Null, ColumnType::Int)]),
            Value::Null
        );
        assert_eq!(
            math(
                ScalarFunc::Power,
                vec![lit_int(2), lit(Value::Null, ColumnType::Int)]
            ),
            Value::Null
        );
    }

    // ----- conditional functions -----

    #[test]
    fn nullif_returns_null_on_equal_else_first() {
        let nullif = |a, b| {
            eval(
                &scalar(ScalarFunc::Nullif, vec![a, b], ColumnType::Int),
                &vec![],
            )
            .unwrap()
        };
        assert_eq!(nullif(lit_int(5), lit_int(5)), Value::Null);
        assert_eq!(nullif(lit_int(5), lit_int(3)), Value::Int(5));
        // NULL operand: a = b is unknown (not true) → returns a.
        assert_eq!(
            nullif(lit(Value::Null, ColumnType::Int), lit_int(5)),
            Value::Null
        );
        assert_eq!(
            nullif(lit_int(5), lit(Value::Null, ColumnType::Int)),
            Value::Int(5)
        );
    }

    #[test]
    fn greatest_least_skip_null() {
        let g = |args| {
            eval(
                &scalar(ScalarFunc::Greatest, args, ColumnType::Int),
                &vec![],
            )
            .unwrap()
        };
        let l = |args| eval(&scalar(ScalarFunc::Least, args, ColumnType::Int), &vec![]).unwrap();
        assert_eq!(g(vec![lit_int(1), lit_int(5), lit_int(3)]), Value::Int(5));
        assert_eq!(l(vec![lit_int(1), lit_int(5), lit_int(3)]), Value::Int(1));
        // NULL arguments are skipped (not propagated).
        assert_eq!(
            g(vec![
                lit_int(1),
                lit(Value::Null, ColumnType::Int),
                lit_int(3)
            ]),
            Value::Int(3)
        );
        assert_eq!(
            l(vec![lit(Value::Null, ColumnType::Int), lit_int(2)]),
            Value::Int(2)
        );
        // All-NULL → NULL.
        assert_eq!(
            g(vec![
                lit(Value::Null, ColumnType::Int),
                lit(Value::Null, ColumnType::Int)
            ]),
            Value::Null
        );
    }

    // ----- RANDOM / SETSEED -----

    #[test]
    fn random_in_range_and_setseed_returns_bool() {
        // SETSEED returns BOOL true once applied.
        assert_eq!(
            eval(
                &scalar(ScalarFunc::Setseed, vec![lit_float(0.5)], ColumnType::Bool),
                &vec![]
            )
            .unwrap(),
            Value::Bool(true)
        );
        // RANDOM() (no args) is a FLOAT in [0, 1).
        match eval(
            &scalar(ScalarFunc::Random, vec![], ColumnType::Float),
            &vec![],
        )
        .unwrap()
        {
            Value::Float(v) => assert!((0.0..1.0).contains(&v), "RANDOM() out of range: {v}"),
            other => panic!("expected Float, got {other:?}"),
        }
    }

    // ----- regex match operator -----

    fn regex(subject: &str, pattern: &str, case_sensitive: bool, negated: bool) -> Value {
        let node = TypedExpr {
            kind: TypedExprKind::RegexMatch {
                expr: Box::new(lit(Value::Text(subject.to_owned()), ColumnType::Text)),
                pattern: Box::new(lit(Value::Text(pattern.to_owned()), ColumnType::Text)),
                case_sensitive,
                negated,
            },
            ty: ColumnType::Bool,
        };
        eval(&node, &vec![]).unwrap()
    }

    #[test]
    fn regex_match_operator_semantics() {
        // `~` case-sensitive match / non-match.
        assert_eq!(regex("hello", "ell", true, false), Value::Bool(true));
        assert_eq!(regex("hello", "^x", true, false), Value::Bool(false));
        // `!~` negates.
        assert_eq!(regex("hello", "ell", true, true), Value::Bool(false));
        // `~*` is case-insensitive; `~` is not.
        assert_eq!(regex("HELLO", "hello", false, false), Value::Bool(true));
        assert_eq!(regex("HELLO", "hello", true, false), Value::Bool(false));
        // Anchors + character classes work (real regex, not LIKE).
        assert_eq!(regex("abc123", "[0-9]+$", true, false), Value::Bool(true));
    }

    #[test]
    fn regex_match_null_and_invalid_pattern() {
        // NULL operand -> NULL.
        let null_node = TypedExpr {
            kind: TypedExprKind::RegexMatch {
                expr: Box::new(lit(Value::Null, ColumnType::Text)),
                pattern: Box::new(lit(Value::Text("a".to_owned()), ColumnType::Text)),
                case_sensitive: true,
                negated: false,
            },
            ty: ColumnType::Bool,
        };
        assert_eq!(eval(&null_node, &vec![]).unwrap(), Value::Null);
        // Invalid pattern -> InvalidRegex error.
        let bad = TypedExpr {
            kind: TypedExprKind::RegexMatch {
                expr: Box::new(lit(Value::Text("x".to_owned()), ColumnType::Text)),
                pattern: Box::new(lit(Value::Text("(".to_owned()), ColumnType::Text)),
                case_sensitive: true,
                negated: false,
            },
            ty: ColumnType::Bool,
        };
        assert!(matches!(eval(&bad, &vec![]), Err(Error::InvalidRegex(_))));
    }

    // ----- JSON path operators #> / #>> -----

    fn json_path(doc: &str, path: &[&str], text_form: bool) -> Value {
        let elems = path.iter().map(|p| Value::Text((*p).to_owned())).collect();
        let op = if text_form {
            BinaryOp::JsonGetPathText
        } else {
            BinaryOp::JsonGetPath
        };
        let node = bin(
            lit(Value::Json(doc.to_owned()), ColumnType::Json),
            op,
            lit(
                Value::Array(elems),
                ColumnType::Array(nusadb_core::engine::ArrayElem::Text),
            ),
            if text_form {
                ColumnType::Text
            } else {
                ColumnType::Json
            },
        );
        eval(&node, &vec![]).unwrap()
    }

    #[test]
    fn json_path_operators() {
        let doc = r#"{"a":{"b":42},"arr":[10,20,30]}"#;
        // #> returns JSON; #>> returns text.
        assert_eq!(
            json_path(doc, &["a", "b"], false),
            Value::Json("42".to_owned())
        );
        assert_eq!(
            json_path(doc, &["a", "b"], true),
            Value::Text("42".to_owned())
        );
        // Array index via text path element.
        assert_eq!(
            json_path(doc, &["arr", "1"], false),
            Value::Json("20".to_owned())
        );
        // Missing path -> NULL.
        assert_eq!(json_path(doc, &["a", "z"], false), Value::Null);
        // String leaf via #>> is unquoted.
        assert_eq!(
            json_path(r#"{"k":"hi"}"#, &["k"], true),
            Value::Text("hi".to_owned())
        );
    }

    // ----- ENCODE / DECODE base64 -----

    #[test]
    fn base64_encode_matches_rfc4648_vectors() {
        use super::base64_encode;
        // The classic RFC 4648 §10 test vectors exercise every tail length (0/1/2 bytes).
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn base64_encode_wraps_at_76_chars() {
        use super::base64_encode;
        // 57 input bytes → exactly 76 output characters → a single line plus a trailing newline
        // (the reference engine emits a newline after each completed 76-character line).
        let out57 = base64_encode(&[b'a'; 57]);
        assert_eq!(out57.len(), 77);
        assert!(out57.ends_with('\n'));
        assert_eq!(out57.trim_end().len(), 76);
        assert_eq!(out57.matches('\n').count(), 1);
        // 58 bytes → 80 output characters → 76 chars, a newline, then a 4-char remainder (no
        // trailing newline).
        let out58 = base64_encode(&[b'a'; 58]);
        let lines: Vec<&str> = out58.split('\n').collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), 76);
        assert_eq!(lines[1].len(), 4);
        assert!(!out58.ends_with('\n'));
        // Short input is unwrapped, and DECODE ignores the embedded newlines so the round-trip holds.
        assert!(!base64_encode(b"foobar").contains('\n'));
        assert_eq!(
            super::base64_decode(&base64_encode(&[b'a'; 200])).expect("round-trip"),
            vec![b'a'; 200]
        );
    }

    #[test]
    fn reserved_keywords_table_is_sorted_for_binary_search() {
        // `quote_ident` binary-searches this table, which requires ascending order.
        assert!(super::RESERVED_KEYWORDS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn base64_decode_inverts_encode_and_ignores_whitespace() {
        use super::{base64_decode, base64_encode};
        for raw in [
            &b""[..],
            b"f",
            b"fo",
            b"foo",
            b"foobar",
            &[0u8, 255, 128, 1, 254],
        ] {
            let text = base64_encode(raw);
            assert_eq!(base64_decode(&text).expect("round-trip"), raw);
        }
        // Embedded ASCII whitespace (newlines/spaces) is skipped, matching the standard decoder.
        assert_eq!(base64_decode("Zm9v\nYmFy").expect("decode"), b"foobar");
        // A non-alphabet character is rejected.
        assert!(base64_decode("Zm9v*").is_err());
    }

    // ----- TO_NUMBER -----

    #[test]
    fn to_number_reads_digits_sign_and_decimal() {
        use super::to_number_value;
        let num = |s: &str| match to_number_value(s).expect("parse") {
            crate::ast::Value::Numeric(d) => d.format(),
            other => panic!("expected numeric, got {other:?}"),
        };
        // Group separators, currency, and padding are dropped; the decimal point is kept.
        assert_eq!(num("12,345.67"), "12345.67");
        assert_eq!(num("$1,234.50"), "1234.50");
        assert_eq!(num("  48  "), "48");
        // Sign forms: leading '-', and the angle-bracket / parenthesised PR negatives.
        assert_eq!(num("-42"), "-42");
        assert_eq!(num("<12>"), "-12");
        assert_eq!(num("(99)"), "-99");
        // Only the first '.' is the decimal point; later dots are ignored as separators.
        assert_eq!(num("1.234.5"), "1.2345");
        // Text with no digits is an error, not a silent zero.
        assert!(to_number_value("abc").is_err());
    }

    // ----- LIKE ... ESCAPE -----

    #[test]
    fn like_match_without_escape_is_wildcard_only() {
        use super::like_match;
        // `%`/`_` are wildcards; no character escapes them.
        assert!(like_match("abc", "a%", None, false));
        assert!(like_match("axc", "a_c", None, false));
        assert!(!like_match("axc", "a_d", None, false));
    }

    #[test]
    fn like_match_honors_escape_char() {
        use super::like_match;
        // `!%` / `!_` match a *literal* `%` / `_`; wildcards still work alongside.
        assert!(like_match("a%b", "a!%b", Some('!'), false));
        assert!(!like_match("axb", "a!%b", Some('!'), false)); // literal % required, 'x' ≠ '%'
        assert!(like_match("a_b", "a!_b", Some('!'), false));
        assert!(!like_match("aXb", "a!_b", Some('!'), false)); // literal _ required, 'X' ≠ '_'
        // `!!` is a literal escape char; ordinary `%` still globs.
        assert!(like_match("a!b", "a!!b", Some('!'), false));
        assert!(like_match("axyzb", "a%b", Some('!'), false));
        // A trailing escape char has nothing to escape → it is itself a literal.
        assert!(like_match("a!", "a!", Some('!'), false));
    }

    // Deep-gate #12: ILIKE folds case per character, keeping `_` and an alphabetic `ESCAPE` correct.
    #[test]
    fn ilike_folds_case_per_character_and_keeps_escape_and_underscore() {
        use super::like_match;
        // Case-insensitive: letters match regardless of case; `%`/`_` unaffected.
        assert!(like_match("HELLO", "hello", None, true));
        assert!(like_match("HeLLo", "h%O", None, true));
        assert!(!like_match("HELLO", "hxllo", None, true)); // a non-letter mismatch still fails
        // (a) A `_` matches exactly one source character even when its lowercase form is longer:
        // `'İ'` (U+0130) lowercases to two code points, which a `LOWER()`-based ILIKE would break.
        assert!(like_match("İ", "_", None, true));
        // (b) An alphabetic `ESCAPE` keeps its case: `X` escapes the next char (a literal `z`), and the
        // letter still matches case-insensitively — a `LOWER()`-based ILIKE would lose the escape.
        assert!(like_match("aZ", "aXz", Some('X'), true));
        assert!(like_match("AZ", "aXz", Some('X'), true));
        assert!(!like_match("ay", "aXz", Some('X'), true)); // the escaped `z` is required
    }

    // ----- array subscript -----

    #[test]
    fn subscript_min_index_is_null_not_panic() {
        use nusadb_core::engine::ArrayElem;
        // `i64::MIN` must not overflow the 1-based → 0-based conversion (checked_sub).
        let array = TypedExpr {
            kind: TypedExprKind::ArrayLiteral(vec![lit_int(10), lit_int(20)]),
            ty: ColumnType::Array(ArrayElem::Int),
        };
        let subscript = TypedExpr {
            kind: TypedExprKind::Subscript {
                base: Box::new(array),
                index: Box::new(lit_int(i64::MIN)),
            },
            ty: ColumnType::Int,
        };
        assert_eq!(eval(&subscript, &vec![]).unwrap(), Value::Null);
    }
}
