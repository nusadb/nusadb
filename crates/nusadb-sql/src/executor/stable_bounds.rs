//! Index bounds known only when a statement runs.
//!
//! A comparison such as `due_at > now() - interval '1 day'` has a bound the planner cannot know:
//! `now()` reads the transaction's clock, which is pinned only once the statement starts, and a
//! plan may be planned before that (or kept and run again later). So the planner leaves such a
//! `WHERE` on a full scan, and here, when the scan is about to run, each side of a comparison that
//! reads no column and calls nothing less predictable than a stable function is computed once,
//! and the table's indexes are weighed for the comparison with that value, exactly as for a
//! constant written in the query. The `WHERE` is still applied to every row the index returns,
//! and it computes the same value, since a stable function returns one value for the whole
//! statement.

use nusadb_core::{ColumnType, StorageEngine, TableSchema, TxnId};

use crate::analyzer::{Volatility, expr_volatility};
use crate::ast;
use crate::error::Error;
use crate::planner::{IndexMeta, PhysicalOperator, TypedExpr, TypedExprKind};

use super::row::Row;
use super::stream::RowSource;

/// A full scan read through an index instead: the index scan, and the columns of each row the
/// full scan kept (empty for whole rows).
pub(super) struct Narrowed {
    /// The index scan, over whole rows.
    pub(super) scan: PhysicalOperator,
    /// The table columns the replaced scan kept, in order; empty for whole rows.
    keep: Vec<usize>,
}

impl Narrowed {
    /// The index scan `scan` standing for a full scan that kept the table columns `keep` of each
    /// row (empty for whole rows).
    pub(super) const fn new(scan: PhysicalOperator, keep: Vec<usize>) -> Self {
        Self { scan, keep }
    }

    /// The rows of the index scan as they are read, cut down to the columns the replaced scan
    /// kept: a reader that stops early, under a `LIMIT`, reads no further through the index.
    ///
    /// # Errors
    /// Storage errors opening the scan.
    pub(super) fn into_source<'a>(
        self,
        engine: &'a dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Box<dyn RowSource + 'a>, Error> {
        let Self { scan, keep } = self;
        let rows: Box<dyn RowSource + 'a> = match scan {
            PhysicalOperator::IndexScan {
                table,
                index,
                lo,
                hi,
                key_columns,
                direction,
                limit,
                ..
            } => Box::new(super::scan::index_scan_source(
                &table,
                &index,
                &lo,
                &hi,
                key_columns,
                direction,
                limit,
                engine,
                txn,
            )?),
            PhysicalOperator::IndexPoints {
                table,
                index,
                points,
                key_columns,
                ..
            } => Box::new(PointsSource {
                table,
                index,
                points: points.into_iter(),
                key_columns,
                current: None,
                engine,
                txn,
            }),
            other => Box::new(super::stream::Materialized(
                super::ops::execute_op(&other, engine, txn)?.into_iter(),
            )),
        };
        if keep.is_empty() {
            return Ok(rows);
        }
        Ok(Box::new(KeptColumns { rows, keep }))
    }

    /// The rows of the index scan, cut down to the columns the replaced scan kept.
    ///
    /// # Errors
    /// Storage errors.
    pub(super) fn rows(&self, engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
        let rows = super::ops::execute_op(&self.scan, engine, txn)?;
        if self.keep.is_empty() {
            return Ok(rows);
        }
        Ok(rows
            .into_iter()
            .map(|row| {
                self.keep
                    .iter()
                    .map(|&c| row.get(c).cloned().unwrap_or(ast::Value::Null))
                    .collect()
            })
            .collect())
    }
}

/// The rows of each key of an index in turn, read through one index cursor per key, opened when
/// the one before is drained.
struct PointsSource<'a> {
    /// The table the index is on.
    table: TableSchema,
    /// The index.
    index: String,
    /// The keys not read yet.
    points: std::vec::IntoIter<Vec<ast::Value>>,
    /// How many leading index columns each key fixes.
    key_columns: usize,
    /// The cursor of the key being read.
    current: Option<super::scan::IndexScanSource>,
    /// The engine read through.
    engine: &'a dyn StorageEngine,
    /// The reading transaction.
    txn: TxnId,
}

impl RowSource for PointsSource<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        loop {
            if let Some(current) = self.current.as_mut() {
                if let Some(row) = current.try_next()? {
                    return Ok(Some(row));
                }
                self.current = None;
            }
            let Some(point) = self.points.next() else {
                return Ok(None);
            };
            let key = std::ops::Bound::Included(point);
            self.current = Some(super::scan::index_scan_source(
                &self.table,
                &self.index,
                &key,
                &key,
                self.key_columns,
                nusadb_core::engine::ScanDirection::Forward,
                None,
                self.engine,
                self.txn,
            )?);
        }
    }
}

/// The rows of `rows`, each cut down to the table columns `keep`, in order.
struct KeptColumns<'a> {
    /// The whole rows.
    rows: Box<dyn RowSource + 'a>,
    /// The table columns kept.
    keep: Vec<usize>,
}

impl RowSource for KeptColumns<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        Ok(self.rows.try_next()?.map(|row| {
            self.keep
                .iter()
                .map(|&c| row.get(c).cloned().unwrap_or(ast::Value::Null))
                .collect()
        }))
    }
}

/// The index scan to read `input` through when it is a full scan of a table and `predicate` the
/// `WHERE` above it, once each stable comparison bound of the `WHERE` is computed; `None` keeps
/// `input`.
///
/// # Errors
/// Storage errors.
pub(super) fn narrowed_input(
    input: &PhysicalOperator,
    predicate: &TypedExpr,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<Narrowed>, Error> {
    let PhysicalOperator::SeqScan { table, columns } = input else {
        return Ok(None);
    };
    if super::recursive::working_set(table.id).is_some()
        || matches!(expr_volatility(predicate), Some((Volatility::Volatile, _)))
    {
        return Ok(None);
    }
    let mut computed = predicate.clone();
    if !compute_stable_bounds(&mut computed) {
        return Ok(None);
    }
    // The comparisons with a constant, over the table's own column ordinals: the index range they
    // give holds every row the whole `WHERE` keeps, and the `WHERE` still runs on each row.
    let mut bounds = Vec::new();
    bound_conjuncts(&computed, columns, &mut bounds);
    let Some(bound) = bounds.into_iter().reduce(|left, right| TypedExpr {
        kind: TypedExprKind::Binary {
            left: Box::new(left),
            op: ast::BinaryOp::And,
            right: Box::new(right),
        },
        ty: ColumnType::Bool,
    }) else {
        return Ok(None);
    };
    let metas = column_index_metas(table, engine, txn)?;
    if metas.is_empty() {
        return Ok(None);
    }
    let stats = engine.table_stats(table.id)?;
    let ctx = stats
        .as_ref()
        .map(|stats| super::cost::ScanStats::new(table, stats));
    Ok(
        crate::planner::try_index_scan_for(table, &metas, &bound, ctx.as_ref())
            .filter(|op| {
                matches!(
                    op,
                    PhysicalOperator::IndexScan { .. } | PhysicalOperator::IndexPoints { .. }
                )
            })
            .map(|scan| Narrowed {
                scan,
                keep: columns.clone(),
            }),
    )
}

/// The conjuncts of the top-level `AND` chain of `filter` that compare one column with literals
/// (`col <op> literal` either way round, `col BETWEEN literal AND literal`), with each column
/// ordinal of the scan's row (`columns`, empty for whole rows) turned into the table's own.
fn bound_conjuncts(filter: &TypedExpr, columns: &[usize], out: &mut Vec<TypedExpr>) {
    use ast::BinaryOp as B;
    let literal = |e: &TypedExpr| matches!(e.kind, TypedExprKind::Literal(_));
    let column = |e: &TypedExpr| match e.kind {
        TypedExprKind::Column(ordinal) if columns.is_empty() => Some(ordinal),
        TypedExprKind::Column(ordinal) => columns.get(ordinal).copied(),
        _ => None,
    };
    let table_column = |e: &TypedExpr, ordinal: usize| TypedExpr {
        kind: TypedExprKind::Column(ordinal),
        ty: e.ty,
    };
    match &filter.kind {
        TypedExprKind::Binary {
            left,
            op: B::And,
            right,
        } => {
            bound_conjuncts(left, columns, out);
            bound_conjuncts(right, columns, out);
        },
        TypedExprKind::Binary {
            left,
            op: op @ (B::Eq | B::Lt | B::LtEq | B::Gt | B::GtEq),
            right,
        } => {
            let (left, right) = match (column(left), column(right)) {
                (Some(c), None) if literal(right) => (table_column(left, c), (**right).clone()),
                (None, Some(c)) if literal(left) => ((**left).clone(), table_column(right, c)),
                _ => return,
            };
            out.push(TypedExpr {
                kind: TypedExprKind::Binary {
                    left: Box::new(left),
                    op: *op,
                    right: Box::new(right),
                },
                ty: filter.ty,
            });
        },
        TypedExprKind::Between {
            expr,
            negated: false,
            symmetric: false,
            low,
            high,
        } if literal(low) && literal(high) => {
            if let Some(c) = column(expr) {
                let mut between = filter.clone();
                if let TypedExprKind::Between { expr, .. } = &mut between.kind {
                    **expr = table_column(expr, c);
                }
                out.push(between);
            }
        },
        _ => {},
    }
}

/// Put the computed value in place of each stable side of the comparisons in the top-level `AND`
/// chain of `filter` (`col <op> side`, either way round, and `col BETWEEN side AND side`). Whether
/// any was replaced.
fn compute_stable_bounds(filter: &mut TypedExpr) -> bool {
    use ast::BinaryOp as B;
    match &mut filter.kind {
        TypedExprKind::Binary {
            left,
            op: B::And,
            right,
        } => {
            let left = compute_stable_bounds(left);
            compute_stable_bounds(right) || left
        },
        TypedExprKind::Binary {
            left,
            op: B::Eq | B::Lt | B::LtEq | B::Gt | B::GtEq,
            right,
        } => match (&left.kind, &right.kind) {
            (TypedExprKind::Column(_), _) => compute_side(right),
            (_, TypedExprKind::Column(_)) => compute_side(left),
            _ => false,
        },
        TypedExprKind::Between {
            expr, low, high, ..
        } if matches!(expr.kind, TypedExprKind::Column(_)) => {
            let low = compute_side(low);
            compute_side(high) || low
        },
        _ => false,
    }
}

/// Compute `side` into a literal of its type when it reads no column, outer column, aggregate or
/// subquery, calls no user function, and calls at least one stable built-in (a side of immutable
/// built-ins only was folded by the planner already). Whether it was replaced.
fn compute_side(side: &mut TypedExpr) -> bool {
    if !matches!(expr_volatility(side), Some((Volatility::Stable, _))) || !self_contained(side) {
        return false;
    }
    // A bound that fails to compute keeps the full scan: the `WHERE` raises the error itself if a
    // row reaches it, and none may.
    let Ok(value) = super::eval::eval(side, &Vec::new()) else {
        return false;
    };
    *side = TypedExpr {
        kind: TypedExprKind::Literal(value),
        ty: side.ty,
    };
    true
}

/// Whether `expr` can be computed with no row: it reads no column, outer column or aggregate, and
/// holds no subquery and no call of a user function, whose volatility is not known.
fn self_contained(expr: &TypedExpr) -> bool {
    let mut pending = vec![expr];
    while let Some(node) = pending.pop() {
        if matches!(
            node.kind,
            TypedExprKind::Column(_)
                | TypedExprKind::OuterColumn { .. }
                | TypedExprKind::AggregateRef(_)
                | TypedExprKind::ScalarUdf { .. }
                | TypedExprKind::NusaCall { .. }
                | TypedExprKind::SetReturning { .. }
        ) {
            return false;
        }
        let (operands, plans) = node.operands();
        if !plans.is_empty() {
            return false;
        }
        pending.extend(operands);
    }
    true
}

/// The committed indexes of `table` keyed on plain columns over every row, as planner metadata.
pub(super) fn column_index_metas(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<IndexMeta>, Error> {
    let mut metas = Vec::new();
    for info in super::scannable_indexes_of(engine, txn, table)? {
        if info.predicate.is_some() || !info.key_exprs.is_empty() {
            continue;
        }
        let columns: Option<Vec<usize>> = info
            .columns
            .iter()
            .map(|col| table.columns.iter().position(|c| &c.name == col))
            .collect();
        match columns {
            Some(columns) if !columns.is_empty() => metas.push(IndexMeta {
                name: info.name,
                columns,
                key_exprs: Vec::new(),
                unique: info.unique,
                predicate: None,
            }),
            _ => {},
        }
    }
    Ok(metas)
}
