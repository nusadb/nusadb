//! Where the output columns of a statement come from, for a client's column metadata.
//!
//! An output column that is a table's column read as it is (through any filter, sort, join, grouping
//! or view) reports that table and column, whether it can hold `NULL` and whether it takes its
//! values from a sequence it owns (an identity or `SERIAL` column). Any other output column (an
//! expression, a constant, an aggregate, a set operation's) reports
//! no source. A view's column reports the column of the table the view reads, and so does a column
//! of a common table expression that is read in place; one computed once on its own has none.

use nusadb_core::{ColumnType, StorageEngine, TableSchema, TxnId};

use crate::ast;
use crate::error::Error;
use crate::planner::{PhysicalOperator, PhysicalPlan, Projection, TypedExprKind};

/// The source of one output column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnOrigin {
    /// The schema of the table the column is read from.
    pub schema: String,
    /// The table the column is read from.
    pub table: String,
    /// The table column.
    pub column: String,
    /// The column's declared type, with its length, precision or dimension.
    pub declared: ColumnType,
    /// Whether the output column can hold `NULL`: the table column is not declared `NOT NULL`, or
    /// an outer join can pad it with `NULL`.
    pub nullable: bool,
    /// Whether the column takes its values from a sequence it owns.
    pub identity: bool,
}

/// The source of each output column of `plan`, in output order; `None` for a column with no
/// source table column. Empty for a statement that returns no rows.
///
/// # Errors
/// Propagates the catalog read that tells identity columns apart.
pub fn plan_column_origins(
    plan: &PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Option<ColumnOrigin>>, Error> {
    let width = super::describe_columns(plan).len();
    let mut origins = match plan {
        PhysicalPlan::Select(op, _) => op_origins(op),
        PhysicalPlan::Insert(p) => returning_origins(&p.table, &p.returning),
        PhysicalPlan::Update(p) => returning_origins(&p.table, &p.returning),
        PhysicalPlan::Delete(p) => returning_origins(&p.table, &p.returning),
        _ => Vec::new(),
    };
    origins.resize(width, None);
    mark_identity(&mut origins, engine, txn)?;
    Ok(origins)
}

/// [`plan_column_origins`] of a query's operator tree.
///
/// # Errors
/// As [`plan_column_origins`].
pub(super) fn query_column_origins(
    op: &PhysicalOperator,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Option<ColumnOrigin>>, Error> {
    let width = super::ops::output_columns(op).len();
    let mut origins = op_origins(op);
    origins.resize(width, None);
    mark_identity(&mut origins, engine, txn)?;
    Ok(origins)
}

/// Whether `table` is one a query made for itself (a common table expression's rows, a
/// data-modifying `WITH`'s), which is no table of the catalog.
const fn is_synthetic(table: &TableSchema) -> bool {
    table.id.0 > u64::MAX / 2
}

fn table_origin(table: &TableSchema, ordinal: usize) -> Option<ColumnOrigin> {
    if is_synthetic(table) {
        return None;
    }
    let column = table.columns.get(ordinal)?;
    Some(ColumnOrigin {
        schema: table.schema.clone(),
        table: table.name.clone(),
        column: column.name.clone(),
        declared: column.ty,
        nullable: column.nullable,
        identity: false,
    })
}

fn whole_table(table: &TableSchema) -> Vec<Option<ColumnOrigin>> {
    (0..table.columns.len())
        .map(|i| table_origin(table, i))
        .collect()
}

fn returning_origins(table: &TableSchema, returning: &[Projection]) -> Vec<Option<ColumnOrigin>> {
    let row = whole_table(table);
    projected(&row, returning)
}

fn projected(input: &[Option<ColumnOrigin>], columns: &[Projection]) -> Vec<Option<ColumnOrigin>> {
    columns
        .iter()
        .map(|c| match c.expr.kind {
            TypedExprKind::Column(i) => input.get(i).cloned().flatten(),
            _ => None,
        })
        .collect()
}

fn nullable(mut origins: Vec<Option<ColumnOrigin>>) -> Vec<Option<ColumnOrigin>> {
    for origin in origins.iter_mut().flatten() {
        origin.nullable = true;
    }
    origins
}

/// The two sides of a join, concatenated, with the side an outer join pads made nullable. A column
/// a `USING` or `NATURAL` join merges (`merged` holds its left and right place in the joined row)
/// takes its values from the left side in an inner or left join, from the right side in a right
/// join, and from either in a full join, where it reports no source.
fn joined(
    left: &PhysicalOperator,
    right: &PhysicalOperator,
    left_width: usize,
    right_width: usize,
    kind: ast::JoinKind,
    merged: &[(usize, usize)],
) -> Vec<Option<ColumnOrigin>> {
    let mut l = op_origins(left);
    l.resize(left_width, None);
    let mut r = op_origins(right);
    r.resize(right_width, None);
    let (l, r) = match kind {
        ast::JoinKind::Left => (l, nullable(r)),
        ast::JoinKind::Right => (nullable(l), r),
        ast::JoinKind::Full => (nullable(l), nullable(r)),
        ast::JoinKind::Inner | ast::JoinKind::Cross => (l, r),
    };
    let mut row: Vec<Option<ColumnOrigin>> = l.into_iter().chain(r).collect();
    for &(kept, from_right) in merged {
        let origin = match kind {
            ast::JoinKind::Right => row.get(from_right).cloned().flatten(),
            ast::JoinKind::Full => None,
            ast::JoinKind::Left | ast::JoinKind::Inner | ast::JoinKind::Cross => {
                continue;
            },
        };
        if let Some(slot) = row.get_mut(kept) {
            *slot = origin;
        }
    }
    row
}

/// The source of each column of the rows `op` yields (its row layout), as far as it is known: a
/// shorter list leaves the rest without a source.
fn op_origins(op: &PhysicalOperator) -> Vec<Option<ColumnOrigin>> {
    crate::stack::grow_if_short(|| op_origins_step(op))
}

fn op_origins_step(op: &PhysicalOperator) -> Vec<Option<ColumnOrigin>> {
    use PhysicalOperator as O;
    match op {
        O::SeqScan { table, columns } => {
            if columns.is_empty() {
                whole_table(table)
            } else {
                columns.iter().map(|&c| table_origin(table, c)).collect()
            }
        },
        O::IndexScan { table, .. } | O::IndexPoints { table, .. } | O::VectorKnn { table, .. } => {
            whole_table(table)
        },
        O::Sample { input, .. }
        | O::LockRows { input, .. }
        | O::Filter { input, .. }
        | O::Sort { input, .. }
        | O::Limit { input, .. }
        | O::Distinct { input }
        | O::DistinctOn { input, .. }
        | O::Window { input, .. } => op_origins(input),
        O::Project { input, columns } | O::ProjectSet { input, columns, .. } => {
            projected(&op_origins(input), columns)
        },
        O::GroupAggregate {
            input, group_keys, ..
        } => {
            let row = op_origins(input);
            group_keys
                .iter()
                .map(|key| match key.kind {
                    TypedExprKind::Column(i) => row.get(i).cloned().flatten(),
                    _ => None,
                })
                .collect()
        },
        // A grouping set that leaves a key out pads it with NULL.
        O::GroupingSetsAggregate {
            input, group_keys, ..
        } => {
            let row = op_origins(input);
            nullable(
                group_keys
                    .iter()
                    .map(|key| match key.kind {
                        TypedExprKind::Column(i) => row.get(i).cloned().flatten(),
                        _ => None,
                    })
                    .collect(),
            )
        },
        O::NestedLoopJoin {
            left,
            right,
            kind,
            left_width,
            right_width,
            coalesce_pairs,
            ..
        }
        | O::HashJoin {
            left,
            right,
            kind,
            left_width,
            right_width,
            coalesce_pairs,
            ..
        } => joined(
            left,
            right,
            *left_width,
            *right_width,
            *kind,
            coalesce_pairs,
        ),
        O::LateralJoin {
            left,
            right,
            kind,
            right_width,
            ..
        } => {
            let left_width = super::ops::output_columns(left)
                .len()
                .max(op_origins(left).len());
            joined(left, right, left_width, *right_width, *kind, &[])
        },
        O::WithRecursive { body, .. } | O::WithModifying { body, .. } => op_origins(body),
        O::ScalarAggregate { .. }
        | O::OneRow
        | O::Values { .. }
        | O::SetOperation(_)
        | O::InfoSchemaScan { .. } => Vec::new(),
    }
}

/// A table's column defaults: its schema, its name, and each `(column, default)` it records.
type LoadedDefaults = (String, String, Vec<(String, String)>);

/// Mark each origin that is an identity or `SERIAL` column of its table.
fn mark_identity(
    origins: &mut [Option<ColumnOrigin>],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    // Only an integer column draws from a sequence it owns; a statement reading none reads no
    // catalog.
    let mut loaded: Vec<LoadedDefaults> = Vec::new();
    for origin in origins.iter_mut().flatten() {
        if !matches!(
            origin.declared,
            ColumnType::Int | ColumnType::SmallInt | ColumnType::BigInt
        ) {
            continue;
        }
        let at = if let Some(at) = loaded
            .iter()
            .position(|(s, t, _)| *s == origin.schema && *t == origin.table)
        {
            at
        } else {
            let key = super::coldefault::catalog_key(&origin.schema, &origin.table);
            loaded.push((
                origin.schema.clone(),
                origin.table.clone(),
                super::coldefault::load_defaults(&key, engine, txn)?,
            ));
            loaded.len() - 1
        };
        origin.identity = loaded.get(at).is_some_and(|(_, _, defaults)| {
            defaults.iter().any(|(column, sql)| {
                *column == origin.column && super::coldefault::draws_from_own_sequence(sql)
            })
        });
    }
    Ok(())
}
