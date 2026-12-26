//! A small join input whose keys are looked up in a large table's index.
//!
//! An inner equi-join of a few rows to a large table on a key the large table indexes would read
//! the whole large table to build or probe a hash table. When statistics say the left input holds
//! few rows, the join reads the left input first, and if its distinct keys are few enough it reads
//! from the right table only the rows with those keys, through the index, one key at a time. The
//! hash join then runs over those rows as it would over the whole table: a right row with any other
//! key could not match, so the result is the same.
//!
//! Statistics can be stale. The left input is read through its stream and held only while its keys
//! stay few and its rows, with the right rows looked up, fit in the memory a join may hold before
//! it spills; past either limit the rows read are dropped and the join runs as it would without
//! the lookup, reading the left input again, spilling if it must.

use nusadb_core::{ColumnType, StorageEngine, TableSchema, TxnId};

use crate::ast;
use crate::error::Error;
use crate::planner::{HashKey, IndexMeta, PhysicalOperator, TypedExpr, TypedExprKind};

use super::row::Row;

/// The most distinct keys looked up one at a time, as for a list of values in a `WHERE`.
const MAX_KEYS: usize = 256;

/// [`MAX_KEYS`] as a row estimate.
const MAX_KEYS_EST: f64 = 256.0;

/// A join whose right input qualifies for the lookup: a full scan of a table, maybe under a filter,
/// keyed on one of its columns that an index on plain columns leads with.
pub(super) struct KeyedRight<'a> {
    /// The right input's table.
    table: &'a TableSchema,
    /// The columns of each row the right scan keeps (empty for whole rows).
    columns: &'a [usize],
    /// The filter above the right scan, if any.
    filter: Option<&'a TypedExpr>,
    /// The right key column, as an ordinal of the table.
    column: usize,
    /// The left key expression, over the left input's row.
    left_key: &'a TypedExpr,
    /// The table's indexes on plain columns.
    metas: Vec<IndexMeta>,
    /// The index the keys are looked up in, as `EXPLAIN` names it.
    pub(super) index: String,
}

/// The right input of the inner join of `left` and `right` on `keys` when its rows can be looked up
/// by the left input's keys; `None` keeps the hash join over the whole right input.
///
/// # Errors
/// Storage errors.
#[allow(
    clippy::too_many_arguments,
    reason = "the join's own fields, passed as the executor holds them"
)]
pub(super) fn keyed_right<'a>(
    left: &PhysicalOperator,
    right: &'a PhysicalOperator,
    keys: &'a [HashKey],
    kind: ast::JoinKind,
    coalesce_pairs: &[(usize, usize)],
    left_width: usize,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<KeyedRight<'a>>, Error> {
    let ([key], ast::JoinKind::Inner, true) = (keys, kind, coalesce_pairs.is_empty()) else {
        return Ok(None);
    };
    let TypedExprKind::Column(joined) = key.right.kind else {
        return Ok(None);
    };
    let Some(ordinal) = joined.checked_sub(left_width) else {
        return Ok(None);
    };
    if key.left.ty != key.right.ty || super::ops::contains_subquery(&key.left) {
        return Ok(None);
    }
    let (scan, filter) = match right {
        PhysicalOperator::Filter { input, predicate } => (input.as_ref(), Some(predicate)),
        other => (other, None),
    };
    let PhysicalOperator::SeqScan { table, columns } = scan else {
        return Ok(None);
    };
    if filter.is_some_and(super::ops::contains_subquery)
        || super::recursive::working_set(table.id).is_some()
    {
        return Ok(None);
    }
    let column = if columns.is_empty() {
        ordinal
    } else {
        match columns.get(ordinal) {
            Some(&c) => c,
            None => return Ok(None),
        }
    };
    // Only worth it when statistics say the left input is small and the right table large.
    let Some(left_table) = super::stream::single_subtree_table(left) else {
        return Ok(None);
    };
    let (Some(left_stats), Some(right_stats)) = (
        engine.table_stats(left_table.id)?,
        engine.table_stats(table.id)?,
    ) else {
        return Ok(None);
    };
    let est_left = super::cost::estimate_rows(
        left,
        Some(&super::cost::ScanStats::new(left_table, &left_stats)),
    );
    let right_ctx = super::cost::ScanStats::new(table, &right_stats);
    let right_rows = right_ctx.row_count();
    if !(est_left.is_finite()
        && est_left <= MAX_KEYS_EST
        && right_rows > 0.0
        && super::cost::prefers_index_scan(right_rows, est_left / right_rows))
    {
        return Ok(None);
    }
    // The left input may be read twice (see the module docs): not when that could change what it
    // returns or does, as a sequence, a random value or a user function could.
    let rendered = format!("{left:?}");
    if super::rendered_plan_varies_per_call(&rendered)
        || rendered.contains("ScalarUdf")
        || rendered.contains("NusaCall")
    {
        return Ok(None);
    }
    let metas = super::stable_bounds::column_index_metas(table, engine, txn)?;
    let Some(sample) = super::ops::sample_value(key.right.ty) else {
        return Ok(None);
    };
    let probe = key_list(table, column, key.right.ty, vec![sample]);
    let Some(
        PhysicalOperator::IndexPoints { index, .. } | PhysicalOperator::IndexScan { index, .. },
    ) = crate::planner::try_index_scan_for(table, &metas, &probe, None)
    else {
        return Ok(None);
    };
    Ok(Some(KeyedRight {
        table,
        columns,
        filter,
        column,
        left_key: &key.left,
        metas,
        index,
    }))
}

/// The left input's rows and the right rows looked up for their keys.
pub(super) type JoinRows = (Vec<Row>, Vec<Row>);

impl KeyedRight<'_> {
    /// The rows of `left` and the right rows whose key is one of theirs, read through the index
    /// and passed through the right input's filter, in the right input's row shape. `None` once
    /// the left input holds more than [`MAX_KEYS`] distinct keys, or the rows read so far need
    /// more memory than a join may hold before it spills: the rows read are dropped and the caller
    /// runs the join without the lookup.
    ///
    /// # Errors
    /// Storage errors, and errors evaluating a key or the filter.
    pub(super) fn rows(
        &self,
        left: &PhysicalOperator,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Option<JoinRows>, Error> {
        let budget = budget();
        let mut used = 0_usize;
        let mut fits = |row: &Row| {
            used = used.saturating_add(super::ops::row_bytes(row));
            budget.is_none_or(|budget| used <= budget)
        };
        let mut left_rows = Vec::new();
        let mut values: Vec<ast::Value> = Vec::new();
        let mut source = super::stream::stream_op(left, engine, txn)?;
        while let Some(row) = source.try_next()? {
            let value = super::eval::eval(self.left_key, &row)?;
            if !matches!(value, ast::Value::Null) && !values.contains(&value) {
                if values.len() == MAX_KEYS {
                    return Ok(None);
                }
                values.push(value);
            }
            if !fits(&row) {
                return Ok(None);
            }
            left_rows.push(row);
        }
        drop(source);
        if values.is_empty() {
            return Ok(Some((left_rows, Vec::new())));
        }
        let list = key_list(self.table, self.column, self.left_key.ty, values);
        let Some(scan) = crate::planner::try_index_scan_for(self.table, &self.metas, &list, None)
        else {
            return Ok(None);
        };
        if !matches!(
            scan,
            PhysicalOperator::IndexPoints { .. } | PhysicalOperator::IndexScan { .. }
        ) {
            return Ok(None);
        }
        let mut right = super::stable_bounds::Narrowed::new(scan, self.columns.to_vec())
            .into_source(engine, txn)?;
        let mut right_rows = Vec::new();
        while let Some(row) = right.try_next()? {
            if let Some(filter) = self.filter
                && !matches!(super::eval::eval(filter, &row)?, ast::Value::Bool(true))
            {
                continue;
            }
            if !fits(&row) {
                return Ok(None);
            }
            right_rows.push(row);
        }
        Ok(Some((left_rows, right_rows)))
    }
}

/// The bytes a join may hold before it spills: the spill threshold when spilling is on, else the
/// statement's `work_mem`; `None` when neither is set.
fn budget() -> Option<usize> {
    super::spill::spill_threshold()
        .or_else(|| Some(super::ops::effective_work_mem()).filter(|&bytes| bytes > 0))
}

/// `column IN (values)` over `table`'s own row, the values literals of type `ty`.
fn key_list(
    table: &TableSchema,
    column: usize,
    ty: ColumnType,
    values: Vec<ast::Value>,
) -> TypedExpr {
    let column_ty = table.columns.get(column).map_or(ty, |c| c.ty);
    TypedExpr {
        kind: TypedExprKind::InList {
            set: None,
            expr: Box::new(TypedExpr {
                kind: TypedExprKind::Column(column),
                ty: column_ty,
            }),
            list: values
                .into_iter()
                .map(|value| TypedExpr {
                    kind: TypedExprKind::Literal(value),
                    ty,
                })
                .collect(),
            negated: false,
        },
        ty: ColumnType::Bool,
    }
}
