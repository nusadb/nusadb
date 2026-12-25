//! Pull-based streaming execution for the linear pipeline.
//!
//! [`execute_op`] materializes every operator into a full `Vec<Row>`, so a subtree holds all its
//! intermediate rows at once. This module adds a [`RowSource`] — a forward-only pull cursor — for
//! the *linear* operators (scan → filter → project → limit), so a consumer (a spilling grace hash
//! join or external sort, landing next) can draw rows one at a time and bound its own memory rather
//! than receive a pre-materialized Vec.
//!
//! With spill configured, a sort, a `DISTINCT` and a sort-based `GROUP BY` stream their output off
//! the merge of their spilled runs, a hash join streams its probe side, and a scalar or hash-folded
//! aggregate pulls its input. The remaining blocking operators (window, `DISTINCT ON`, grouping
//! sets, recursive CTE, …) are materialized once via [`execute_op`] and streamed back through
//! [`Materialized`]. Either way [`stream_op`] yields exactly the rows `execute_op` would, in the
//! same order; it only changes *when* memory is held.

#![allow(clippy::wildcard_imports)]

use std::borrow::Cow;

use nusadb_core::TupleScan;

use super::*;

/// A forward-only pull cursor over an operator's output rows.
pub(super) trait RowSource {
    /// The next row, or `Ok(None)` once the output is exhausted.
    ///
    /// # Errors
    /// Propagates any evaluation or storage error from producing the row.
    fn try_next(&mut self) -> Result<Option<Row>, Error>;
}

/// Streams the rows of each key of an [`PhysicalOperator::IndexPoints`] in turn, through one index
/// cursor per key, opened when the one before is drained.
struct IndexPointsSource<'a> {
    table: &'a TableSchema,
    index: &'a str,
    points: std::slice::Iter<'a, Vec<ast::Value>>,
    key_columns: usize,
    current: Option<super::scan::IndexScanSource>,
    engine: &'a dyn StorageEngine,
    txn: TxnId,
}

impl RowSource for IndexPointsSource<'_> {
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
            let key = std::ops::Bound::Included(point.clone());
            self.current = Some(super::scan::index_scan_source(
                self.table,
                self.index,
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

/// Adapts a fully-materialized `Vec<Row>` (a blocking operator's result) to a [`RowSource`].
pub(super) struct Materialized(pub(super) std::vec::IntoIter<Row>);

impl RowSource for Materialized {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        Ok(self.0.next())
    }
}

/// Streams an external merge sort's output as the merge produces it.
pub(super) struct SortedSource(pub(super) super::spill_sort::SortedInput);

impl RowSource for SortedSource {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        self.0.try_next()
    }
}

/// Counts the rows a streaming source yields and adds the total to the live `EXPLAIN ANALYZE`
/// collection when the source is dropped — so an early stop (e.g. under `LIMIT`) reports the rows
/// actually pulled, not the rows the node could have produced.
struct CountingSource<'a> {
    inner: Box<dyn RowSource + 'a>,
    key: usize,
    count: u64,
}

impl RowSource for CountingSource<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        let row = self.inner.try_next()?;
        if row.is_some() {
            self.count += 1;
        }
        Ok(row)
    }
}

impl Drop for CountingSource<'_> {
    fn drop(&mut self) {
        super::instrument::record(self.key, self.count);
    }
}

/// Wrap a truly-streaming source in the row counter while an `EXPLAIN ANALYZE` collection is live
/// (a no-op box-through otherwise). The materialized fallbacks in [`stream_op`] are deliberately
/// NOT wrapped — their rows are already recorded by `execute_op` itself, and wrapping them again
/// would double-count the node.
fn counted<'a>(op: &PhysicalOperator, src: Box<dyn RowSource + 'a>) -> Box<dyn RowSource + 'a> {
    if super::instrument::enabled() {
        Box::new(CountingSource {
            inner: src,
            key: super::instrument::key(op),
            count: 0,
        })
    } else {
        src
    }
}

/// The `(start, stop, step)` of a `ProjectSet` that is exactly the integer `generate_series(<int
/// literal>, <int literal> [, <int literal>])` over `OneRow`, the shape a lazy counting source
/// streams in O(1) memory. Anything else (temporal series, expression bounds, `WITH ORDINALITY`,
/// extra projection columns) returns `None` and takes the materializing path unchanged.
pub(super) fn lazy_int_series(op: &PhysicalOperator) -> Option<(i64, i64, i64)> {
    let PhysicalOperator::ProjectSet {
        input,
        columns,
        ordinality: false,
        extra_columns,
    } = op
    else {
        return None;
    };
    // Any appended columns (a pair value / multi-array unnest) rule out the lazy counting source.
    if !extra_columns.is_empty() {
        return None;
    }
    if !matches!(**input, PhysicalOperator::OneRow) {
        return None;
    }
    let [column] = columns.as_slice() else {
        return None;
    };
    let crate::planner::TypedExprKind::SetReturning {
        func: ast::SetReturningFunc::GenerateSeries,
        args,
    } = &column.expr.kind
    else {
        return None;
    };
    let lit = |i: usize| match args.get(i).map(|a| &a.kind) {
        Some(crate::planner::TypedExprKind::Literal(ast::Value::Int(v))) => Some(*v),
        _ => None,
    };
    let start = lit(0)?;
    let stop = lit(1)?;
    let step = match args.len() {
        2 => 1,
        3 => lit(2)?,
        _ => return None,
    };
    // A zero step errors at evaluation; keep that loud path on the materializing side.
    (step != 0).then_some((start, stop, step))
}

/// Streams the integer `generate_series` lazily: one `Vec[Int]` row at a time, O(1) state.
/// Mirrors the materializing evaluator: inclusive `stop`, sign-aware direction, clean stop on
/// `i64` overflow. It holds nothing, so it has no row limit of its own (the materializing
/// evaluator keeps its 10M-row bound, which is about the memory it holds); a long series is
/// stopped by `statement_timeout` or a cancel, polled on every row.
struct SeriesSource {
    next: Option<i64>,
    stop: i64,
    step: i64,
}

impl RowSource for SeriesSource {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        let Some(cur) = self.next else {
            return Ok(None);
        };
        let in_range = if self.step > 0 {
            cur <= self.stop
        } else {
            cur >= self.stop
        };
        if !in_range {
            self.next = None;
            return Ok(None);
        }
        crate::cancel::check()?;
        self.next = cur.checked_add(self.step);
        Ok(Some(vec![ast::Value::Int(cur)]))
    }
}

/// Streams a table's MVCC-visible rows straight from the engine cursor, decoding one at a time.
struct ScanSource {
    scan: Box<dyn TupleScan>,
    table: nusadb_core::TableId,
    schema: Vec<ColumnType>,
    /// Projection pushdown: the ascending source ordinals to keep, or empty for the full
    /// row. A non-empty list yields a narrowed row holding just those columns.
    keep: Vec<usize>,
}

impl RowSource for ScanSource {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        let tuple = loop {
            let Some((tid, tuple)) = self.scan.try_next()? else {
                return Ok(None);
            };
            // Under a `LockRows` guard (see `scan_table`): a hidden row is skipped, a replaced one
            // reads as its newer version.
            match super::lock_skip::resolve(self.table, tid) {
                super::lock_skip::Seen::Hide => {},
                super::lock_skip::Seen::Replace(newer) => break newer,
                super::lock_skip::Seen::Keep => break tuple,
            }
        };
        // Cooperative cancellation, matching the materializing `scan_table`.
        crate::cancel::check()?;
        if self.keep.is_empty() {
            Ok(Some(row::decode(&tuple, &self.schema)?))
        } else {
            Ok(Some(row::decode_projected(
                &tuple,
                &self.schema,
                &self.keep,
            )?))
        }
    }
}

/// Streams the `child` rows for which `predicate` evaluates true.
struct FilterSource<'a> {
    child: Box<dyn RowSource + 'a>,
    predicate: TypedExpr,
    correlated: bool,
    engine: &'a dyn StorageEngine,
    txn: TxnId,
}

impl RowSource for FilterSource<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        while let Some(row) = self.child.try_next()? {
            let verdict = if self.correlated {
                eval_correlated(&self.predicate, &row, self.engine, self.txn)?
            } else {
                eval::eval(&self.predicate, &row)?
            };
            if matches!(verdict, ast::Value::Bool(true)) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

/// Streams the `child` rows with each projection column applied.
struct ProjectSource<'a> {
    child: Box<dyn RowSource + 'a>,
    columns: Vec<TypedExpr>,
    any_correlated: bool,
    engine: &'a dyn StorageEngine,
    txn: TxnId,
}

impl RowSource for ProjectSource<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        let Some(row) = self.child.try_next()? else {
            return Ok(None);
        };
        let projected = self
            .columns
            .iter()
            .map(|expr| {
                if self.any_correlated && contains_subquery(expr) {
                    eval_correlated(expr, &row, self.engine, self.txn)
                } else {
                    eval::eval(expr, &row)
                }
            })
            .collect::<Result<Row, _>>()?;
        Ok(Some(projected))
    }
}

/// Streams `child` rows after skipping `skip`, then yields at most `remaining`.
struct LimitSource<'a> {
    child: Box<dyn RowSource + 'a>,
    skip: usize,
    remaining: usize,
}

impl RowSource for LimitSource<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        while self.skip > 0 {
            match self.child.try_next()? {
                Some(_) => self.skip -= 1,
                None => return Ok(None),
            }
        }
        if self.remaining == 0 {
            return Ok(None);
        }
        if let Some(row) = self.child.try_next()? {
            self.remaining -= 1;
            Ok(Some(row))
        } else {
            self.remaining = 0;
            Ok(None)
        }
    }
}

/// Build a pull-based [`RowSource`] for `op`.
///
/// Linear operators (scan / filter / project / limit) stream truly; any other operator is
/// materialized once via [`execute_op`] and adapted, so the result set is identical to
/// `execute_op(op)` — only the memory profile differs.
///
/// # Errors
/// Propagates planning/storage/evaluation errors from building the source chain (a materialized
/// fallback runs its whole operator eagerly here).
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-operator dispatch; length tracks the streamable operator set"
)]
pub(super) fn stream_op<'a>(
    op: &'a PhysicalOperator,
    engine: &'a dyn StorageEngine,
    txn: TxnId,
) -> Result<Box<dyn RowSource + 'a>, Error> {
    crate::stack::check()?;
    match op {
        PhysicalOperator::SeqScan { table, columns } => {
            // The rows of a CTE computed before the statement's body (a recursive one's working set,
            // or one run a single time) stream from memory or from their spill file, keeping only
            // the columns a narrowed scan asks for, as `scan_rows_projected` does.
            if let Some(rows) = super::recursive::working_set(table.id) {
                crate::cancel::check()?;
                return Ok(counted(op, rows.source(columns.clone())?));
            }
            let schema = column_types(table);
            let scan = engine.scan(txn, table.id)?;
            Ok(counted(
                op,
                Box::new(ScanSource {
                    scan,
                    table: table.id,
                    schema,
                    keep: columns.clone(),
                }),
            ))
        },
        // An index range streams from the engine's index cursor rather than being collected first.
        PhysicalOperator::IndexScan {
            table,
            index,
            lo,
            hi,
            key_columns,
            direction,
            limit,
            ..
        } => Ok(counted(
            op,
            Box::new(super::scan::index_scan_source(
                table,
                index,
                lo,
                hi,
                *key_columns,
                *direction,
                *limit,
                engine,
                txn,
            )?),
        )),
        PhysicalOperator::IndexPoints {
            table,
            index,
            points,
            key_columns,
            ..
        } => Ok(counted(
            op,
            Box::new(IndexPointsSource {
                table,
                index,
                points: points.iter(),
                key_columns: *key_columns,
                current: None,
                engine,
                txn,
            }),
        )),
        PhysicalOperator::Filter { input, predicate } => {
            // Pre-resolve any uncorrelated subquery once; a correlated one stays for
            // per-row resolution — exactly as the materializing Filter arm does.
            let predicate = resolved_expr(predicate, engine, txn)?.into_owned();
            let correlated = contains_subquery(&predicate);
            // A full scan whose `WHERE` compares a column with `now()` and the like may be read
            // through an index now that the statement's clock gives the bound its value. Its rows
            // are read here, as the scan built for them lives only in this call.
            let child: Box<dyn RowSource + 'a> =
                match super::stable_bounds::narrowed_input(input, &predicate, engine, txn)? {
                    Some(narrowed) => {
                        Box::new(Materialized(narrowed.rows(engine, txn)?.into_iter()))
                    },
                    None => stream_op(input, engine, txn)?,
                };
            Ok(counted(
                op,
                Box::new(FilterSource {
                    child,
                    predicate,
                    correlated,
                    engine,
                    txn,
                }),
            ))
        },
        PhysicalOperator::Project { input, columns } => {
            let mut columns = columns
                .iter()
                .map(|p| resolved_expr(&p.expr, engine, txn).map(Cow::into_owned))
                .collect::<Result<Vec<_>, _>>()?;
            // Sequence built-ins (nextval/currval/setval) resolve to a literal exactly once, here where
            // the input is structurally a single row — a no-FROM SELECT's `OneRow`. This mirrors the
            // materializing `execute_op` Project arm; without it a bare `SELECT nextval('s')` streamed
            // to a driver (the extended-query path streams) would reach the per-row evaluator and be
            // wrongly rejected. A per-row input leaves the calls unresolved so the evaluator still
            // rejects them loudly (resolving once would under-advance the sequence).
            if matches!(**input, PhysicalOperator::OneRow)
                && columns.iter().any(contains_sequence_call)
            {
                for col in &mut columns {
                    resolve_sequence_calls(col, engine)?;
                }
            }
            let any_correlated = columns.iter().any(contains_subquery);
            Ok(counted(
                op,
                Box::new(ProjectSource {
                    child: stream_op(input, engine, txn)?,
                    columns,
                    any_correlated,
                    engine,
                    txn,
                }),
            ))
        },
        PhysicalOperator::Limit {
            input,
            count,
            offset,
        } => {
            let skip = usize::try_from(*offset).unwrap_or(usize::MAX);
            let remaining = usize::try_from(*count).unwrap_or(usize::MAX);
            Ok(counted(
                op,
                Box::new(LimitSource {
                    child: stream_op(input, engine, txn)?,
                    skip,
                    remaining,
                }),
            ))
        },
        // A scalar aggregate is blocking but needs only its accumulators, not its input:
        // pull the streamed input row by row and fold, where the
        // materializing path held the entire scan and OOMed a full-table `count(*)` past ~1M rows.
        PhysicalOperator::ScalarAggregate { input, calls } => {
            // `COUNT(*)` over a plain scan counts visible tuples without decoding any row.
            let out =
                if let Some(out) = super::agg::scalar_count_star_fast(input, calls, engine, txn)? {
                    out
                } else {
                    let mut child = stream_op(input, engine, txn)?;
                    super::agg::fold_aggregates_streamed(calls, child.as_mut())?
                };
            Ok(counted(op, Box::new(Materialized(vec![out].into_iter()))))
        },
        // A group aggregate likewise folds its streamed input into per-group accumulators:
        // O(groups) memory instead of O(input). With spill configured, a group count the
        // statistics do not bound within half the budget takes the sort-based fold instead, and
        // its groups stream out as they finish, so neither the input nor the output is held.
        PhysicalOperator::GroupAggregate {
            input,
            group_keys,
            calls,
        } => {
            if let Some(cfg) = super::spill::spill_config() {
                let budget = u64::try_from(cfg.threshold_bytes).unwrap_or(u64::MAX);
                match super::ops::estimated_group_state_bytes(input, group_keys, engine) {
                    // A DISTINCT aggregate holds its values per group, which the estimate does not count:
                    // the sort-based fold keeps one group in memory at a time.
                    Some(est) if est <= budget / 2 && !calls.iter().any(|c| c.distinct) => {
                        super::agg::note_stats_hash_agg();
                    },
                    _ => {
                        return Ok(counted(
                            op,
                            super::agg::bounded_group_aggregate(
                                input, group_keys, calls, &cfg, engine, txn,
                            )?,
                        ));
                    },
                }
            }
            let mut child = stream_op(input, engine, txn)?;
            let out = super::agg::run_group_aggregate_streamed(child.as_mut(), group_keys, calls)?;
            // The groups are held whole here, so they answer to the budget like any stage.
            super::ops::enforce_work_mem(&out)?;
            Ok(counted(op, Box::new(Materialized(out.into_iter()))))
        },
        // With spill configured, a sort and a DISTINCT stream their output straight off the merge
        // of their sorted runs, so a result larger than the budget never sits in memory. The sort
        // shapes the merge cannot serve (a top-N, `WITH TIES`, a subquery in a key) keep the
        // materializing path.
        PhysicalOperator::Sort {
            input,
            keys,
            limit_ties: None,
            top_n: None,
        } if !keys.iter().any(|k| contains_subquery(&k.expr)) => {
            match super::spill::spill_config() {
                Some(cfg) => Ok(counted(
                    op,
                    Box::new(SortedSource(super::spill_sort::sorted_input(
                        input, keys, &cfg, engine, txn,
                    )?)),
                )),
                None => Ok(Box::new(Materialized(
                    execute_op(op, engine, txn)?.into_iter(),
                ))),
            }
        },
        // A window over a partition larger than the budget evaluates from disk (see
        // `spill_window`); the limit-aware ranking window keeps its bounded top-N path.
        PhysicalOperator::Window {
            input,
            windows,
            top_n: None,
        } => match super::spill::spill_config() {
            Some(cfg) => Ok(counted(
                op,
                super::spill_window::window_source(input, windows, &cfg, engine, txn)?,
            )),
            None => Ok(Box::new(Materialized(
                execute_op(op, engine, txn)?.into_iter(),
            ))),
        },
        // With spill configured, `DISTINCT ON` and grouping sets bound their memory too (see
        // `spill_grouping`).
        PhysicalOperator::DistinctOn { input, keys } => match super::spill::spill_config() {
            Some(cfg) => Ok(counted(
                op,
                super::spill_grouping::distinct_on_source(input, keys, &cfg, engine, txn)?,
            )),
            None => Ok(Box::new(Materialized(
                execute_op(op, engine, txn)?.into_iter(),
            ))),
        },
        PhysicalOperator::GroupingSetsAggregate {
            input,
            group_keys,
            grouping_sets,
            calls,
        } => match super::spill::spill_config() {
            Some(cfg) => Ok(counted(
                op,
                super::spill_grouping::grouping_sets_source(
                    input,
                    group_keys,
                    grouping_sets,
                    calls,
                    &cfg,
                    engine,
                    txn,
                )?,
            )),
            None => Ok(Box::new(Materialized(
                execute_op(op, engine, txn)?.into_iter(),
            ))),
        },
        PhysicalOperator::Distinct { input } => match super::spill::spill_config() {
            Some(cfg) => Ok(counted(
                op,
                super::ops::sort_based_distinct(input, &cfg, engine, txn)?,
            )),
            None => Ok(Box::new(Materialized(
                execute_op(op, engine, txn)?.into_iter(),
            ))),
        },
        // A literal integer `generate_series` in FROM streams lazily (O(1) state) instead of
        // materializing every element — the common ETL source shape.
        PhysicalOperator::ProjectSet { .. } => match lazy_int_series(op) {
            Some((start, stop, step)) => Ok(counted(
                op,
                Box::new(SeriesSource {
                    next: Some(start),
                    stop,
                    step,
                }),
            )),
            None => Ok(Box::new(Materialized(
                execute_op(op, engine, txn)?.into_iter(),
            ))),
        },
        // A hash join streams its OUTPUT: the build (right) side is
        // materialized + indexed exactly as the materializing arm does — that is the memory the
        // join inherently needs — but the probe (left) side is pulled row by row and every output
        // row is emitted as produced. A `LIMIT` / aggregate / filter above the join therefore
        // holds O(build side) instead of O(probe + join output).
        //
        // With spill configured (the server default), the build side is collected under the
        // spill budget FIRST (residual): if it fits, the join streams
        // exactly as above. `LIMIT 5` over `orders(1M) JOIN dim(100)` ran out of memory here
        // because this arm used to be disabled whenever spill was on, falling back to the
        // materializing path that buffered the whole 1M-row probe input. Only a build side that
        // genuinely overflows the budget takes the blocking grace partitioning (which streams
        // both inputs to disk, bounded).
        PhysicalOperator::HashJoin {
            left,
            right,
            keys,
            residual,
            kind,
            left_width,
            right_width,
            coalesce_pairs,
        } => {
            // Pre-resolve the residual (only it can carry a subquery), as every arm does.
            let resolved = residual
                .as_ref()
                .map(|r| resolved_expr(r, engine, txn).map(Cow::into_owned))
                .transpose()?;
            // (build-side selection, v1 gate): for an INNER equi-join with no
            // USING/NATURAL merge whose two inputs both resolve against ONE table's statistics
            // (the self-join shape), build on the LEFT when it is estimated decisively smaller
            // — instead of unconditionally materializing the right. The canonical win is a
            // pushed-down selective filter on the left of a self-join: a thousand-row build
            // replaces a millions-row one, and the big side streams as the probe. Everything
            // outside the gates keeps today's build-right path.
            // A few left rows joined to a large table on a key it indexes: the left input is read
            // first and the right rows with its keys are looked up in the index, so the large
            // table is not read in full. The hash table is then built on the left rows.
            if let Some(keyed) = super::keyed_join::keyed_right(
                left,
                right,
                keys,
                *kind,
                coalesce_pairs,
                *left_width,
                engine,
                txn,
            )? {
                let left_rows = execute_op(left, engine, txn)?;
                let right: Box<dyn RowSource + 'a> = match keyed.rows(&left_rows, engine, txn)? {
                    Some(rows) => Box::new(Materialized(rows.into_iter())),
                    None => stream_op(right, engine, txn)?,
                };
                let table = super::join::JoinIndex::build_left(&left_rows, keys, *left_width)?;
                return Ok(counted(
                    op,
                    Box::new(HashJoinLeftBuildSource {
                        right,
                        left_rows,
                        table,
                        keys,
                        residual: resolved,
                        left_width: *left_width,
                        pending: std::collections::VecDeque::new(),
                        padded: vec![ast::Value::Null; *left_width],
                        pulled: 0,
                    }),
                ));
            }
            if let Some(left_rows) =
                left_build_rows(left, right, *kind, coalesce_pairs, engine, txn)?
            {
                let table = super::join::JoinIndex::build_left(&left_rows, keys, *left_width)?;
                return Ok(counted(
                    op,
                    Box::new(HashJoinLeftBuildSource {
                        right: stream_op(right, engine, txn)?,
                        left_rows,
                        table,
                        keys,
                        residual: resolved,
                        left_width: *left_width,
                        pending: std::collections::VecDeque::new(),
                        padded: vec![ast::Value::Null; *left_width],
                        pulled: 0,
                    }),
                ));
            }
            let (right_rows, budget) = match super::spill::spill_config() {
                // No spill: materialize the build side via the ordinary operator path.
                None => (execute_op(right, engine, txn)?, None),
                Some(cfg) => {
                    match super::join::grace_build_or_partition(
                        left,
                        right,
                        keys,
                        resolved.as_ref(),
                        *kind,
                        *left_width,
                        *right_width,
                        &cfg,
                        engine,
                        txn,
                    )? {
                        super::join::GraceBuild::Fits(rows, budget) => (rows, Some(budget)),
                        // Build overflowed: both inputs are partitioned to disk, and the join's
                        // rows stream out a partition pair at a time.
                        super::join::GraceBuild::Partitioned(parts) => {
                            return Ok(counted(
                                op,
                                Box::new(UsingMerged {
                                    inner: parts,
                                    pairs: coalesce_pairs,
                                }),
                            ));
                        },
                    }
                },
            };
            let source = open_hash_join_source(
                left,
                right_rows,
                keys,
                resolved,
                *kind,
                *left_width,
                *right_width,
                coalesce_pairs,
                engine,
                txn,
            )?;
            // The build side is held, with its index, while the probe side streams past it.
            let source = match budget {
                Some(budget) => Box::new(Holding {
                    inner: source,
                    budget,
                }),
                None => source,
            };
            Ok(counted(op, source))
        },
        // A nested-loop join streams its output: the inner (right) side is collected once, as the
        // materializing join collects it, and the outer side is pulled row by row, each joined row
        // handed on as it is made. What it holds is the inner side, never the product: a count or a
        // filter over a cross join of two large inputs keeps one input in memory, not both
        // multiplied.
        PhysicalOperator::NestedLoopJoin {
            left,
            right,
            predicate,
            kind,
            left_width,
            right_width,
            coalesce_pairs,
        } => {
            let (right_rows, held) = super::ops::collect_holding(right, engine, txn)?;
            // A subquery in the JOIN ON predicate is uncorrelated, so resolve it once up front.
            let predicate = resolved_expr(predicate, engine, txn)?.into_owned();
            let right_matched = vec![false; right_rows.len()];
            Ok(counted(
                op,
                Box::new(NestedLoopJoinSource {
                    left: stream_op(left, engine, txn)?,
                    right_rows,
                    _held: held,
                    predicate,
                    kind: *kind,
                    left_width: *left_width,
                    right_width: *right_width,
                    coalesce_pairs,
                    right_matched,
                    current: None,
                    next_right: 0,
                    left_matched: false,
                    drain_at: None,
                    steps: 0,
                }),
            ))
        },
        // A lateral join (a table function in FROM is one) streams its output the same way: its
        // right side is run again for each left row, under that row, and only that run's rows are
        // held while they are joined.
        PhysicalOperator::LateralJoin {
            left,
            right,
            predicate,
            kind,
            right_width,
        } => {
            // The predicate spans `[left ++ right]` and never references the outer scope, so any
            // subquery in it is uncorrelated: resolve it once up front.
            let predicate = resolved_expr(predicate, engine, txn)?.into_owned();
            Ok(counted(
                op,
                Box::new(LateralJoinSource {
                    left: stream_op(left, engine, txn)?,
                    right,
                    predicate,
                    keep_unmatched_left: matches!(kind, ast::JoinKind::Left | ast::JoinKind::Full),
                    right_width: *right_width,
                    engine,
                    txn,
                    current: None,
                    right_rows: Vec::new().into_iter(),
                    left_matched: false,
                }),
            ))
        },
        // A `UNION ALL` with no `ORDER BY` or `LIMIT` of its own passes its branches' rows on as each
        // branch makes them, one branch after the other: it holds nothing of its own, so a count or
        // a filter over a `UNION ALL` of large inputs needs only what its branches need. The CTEs
        // it computes once stay bound until the last branch is read.
        PhysicalOperator::SetOperation(set_op)
            if set_op.order_by.is_empty()
                && set_op.limit.is_none()
                && union_all_only(&set_op.tree) =>
        {
            let bound = super::ops::run_once(&set_op.run_once, engine, txn)?;
            let mut branches = Vec::new();
            union_all_branches(&set_op.tree, &mut branches);
            Ok(counted(
                op,
                Box::new(UnionAllSource {
                    branches: branches.into_iter(),
                    current: None,
                    engine,
                    txn,
                    _bound: bound,
                }),
            ))
        },
        // With spill configured, any other set operation streams its rows off the merge of its
        // sorted branches (sorted again for its own ORDER BY, cut at its LIMIT), so a count or a
        // filter over a large UNION / INTERSECT / EXCEPT holds none of its result.
        PhysicalOperator::SetOperation(set_op) if super::spill::spill_config().is_some() => {
            let Some(cfg) = super::spill::spill_config() else {
                return Ok(Box::new(Materialized(
                    execute_op(op, engine, txn)?.into_iter(),
                )));
            };
            let bound = super::ops::run_once(&set_op.run_once, engine, txn)?;
            let merged = super::spill_setop::set_tree_source(
                &set_op.tree,
                set_op.columns.len(),
                &cfg,
                engine,
                txn,
            )?;
            let mut source: Box<dyn RowSource + 'a> = Box::new(merged);
            if !set_op.order_by.is_empty() {
                source = Box::new(SortedSource(super::spill_sort::sorted_rows(
                    source.as_mut(),
                    &set_op.order_by,
                    &cfg,
                )?));
            }
            if let Some(limit) = set_op.limit {
                source = Box::new(LimitSource {
                    child: source,
                    skip: 0,
                    remaining: usize::try_from(limit).unwrap_or(usize::MAX),
                });
            }
            Ok(counted(
                op,
                Box::new(WithBound {
                    inner: source,
                    _bound: bound,
                }),
            ))
        },
        // Inherently blocking or rarer operators: materialize once, then stream the buffer. Result is
        // identical to `execute_op`; converting these to spill internally is the next phase.
        _ => Ok(Box::new(Materialized(
            execute_op(op, engine, txn)?.into_iter(),
        ))),
    }
}

/// A source read while the rows of the CTEs its operation computes once stay bound.
struct WithBound<'a> {
    inner: Box<dyn RowSource + 'a>,
    _bound: Vec<super::recursive::WorkingSetGuard>,
}

impl RowSource for WithBound<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        self.inner.try_next()
    }
}

/// The rows of a join over `USING` / `NATURAL` columns, each merged column filled from its right
/// copy where the left one is `NULL` (see
/// [`merge_join_using_columns`](super::join::merge_join_using_columns)).
struct UsingMerged<'a> {
    inner: Box<dyn RowSource + 'a>,
    pairs: &'a [(usize, usize)],
}

impl RowSource for UsingMerged<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        let Some(mut row) = self.inner.try_next()? else {
            return Ok(None);
        };
        super::join::merge_using_columns_of(&mut row, self.pairs);
        Ok(Some(row))
    }
}

/// What a stage pulled from its input while what it held stayed within its work memory.
pub(super) enum Held<'a> {
    /// The whole input, which fit, and what it holds of the work memory and the shares, to be kept
    /// while the rows, or what is computed from them, are held.
    All(Vec<Row>, super::spill::MemBudget),
    /// More than fit: the rows held, the one that did not fit, then the rest of the input, as one
    /// source.
    Overflow(Box<dyn RowSource + 'a>),
}

/// Pull `source` into memory while its rows fit `limit` bytes (each counted `weight` times what
/// [`row_bytes`](super::ops::row_bytes) counts, for what the in-memory algorithm builds over them)
/// and the statement's and the server's shares: a stage that fits runs its in-memory algorithm
/// over [`Held::All`], one that does not goes on with its spilling one over [`Held::Overflow`],
/// which yields every row once, in the order `source` did.
///
/// # Errors
/// Propagates the source's errors.
pub(super) fn hold_within<'a>(
    mut source: Box<dyn RowSource + 'a>,
    limit: usize,
    weight: usize,
) -> Result<Held<'a>, Error> {
    let mut held: Vec<Row> = Vec::new();
    let mut budget = super::spill::MemBudget::new(limit);
    while let Some(row) = source.try_next()? {
        if !budget.admit_bytes(super::ops::row_bytes(&row).saturating_mul(weight)) {
            return Ok(Held::Overflow(Box::new(HeldThenRest {
                held: held.into_iter(),
                next: Some(row),
                rest: source,
            })));
        }
        held.push(row);
    }
    Ok(Held::All(held, budget))
}

/// A source read while it keeps its share of memory: the rows it yields, or what they were
/// computed from, are still held.
pub(super) struct Holding<'a> {
    pub(super) inner: Box<dyn RowSource + 'a>,
    pub(super) budget: super::spill::MemBudget,
}

impl RowSource for Holding<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        let row = self.inner.try_next()?;
        if row.is_none() {
            // Read to the end: what it held is gone.
            self.budget.reset();
        }
        Ok(row)
    }
}

/// The rows collected before a stage outgrew its budget, the row that did, then the rest of its
/// input.
pub(super) struct HeldThenRest<'a> {
    held: std::vec::IntoIter<Row>,
    next: Option<Row>,
    rest: Box<dyn RowSource + 'a>,
}

impl<'a> HeldThenRest<'a> {
    /// `held`, then `next`, then what `rest` yields.
    pub(super) fn new(held: Vec<Row>, next: Row, rest: Box<dyn RowSource + 'a>) -> Self {
        Self {
            held: held.into_iter(),
            next: Some(next),
            rest,
        }
    }
}

impl RowSource for HeldThenRest<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        if let Some(row) = self.held.next() {
            return Ok(Some(row));
        }
        if let Some(row) = self.next.take() {
            return Ok(Some(row));
        }
        self.rest.try_next()
    }
}

/// Whether every operation of `tree` is `UNION ALL`.
fn union_all_only(tree: &SetOpTree<PhysicalOperator>) -> bool {
    crate::stack::grow_if_short(move || union_all_only_step(tree))
}

/// [`union_all_only`], with the stack to go on with.
fn union_all_only_step(tree: &SetOpTree<PhysicalOperator>) -> bool {
    match tree {
        SetOpTree::Leaf(_) => true,
        SetOpTree::Node {
            op,
            all,
            left,
            right,
        } => *op == ast::SetOp::Union && *all && union_all_only(left) && union_all_only(right),
    }
}

/// The branches of a `UNION ALL` tree, left to right.
fn union_all_branches<'a>(
    tree: &'a SetOpTree<PhysicalOperator>,
    out: &mut Vec<&'a PhysicalOperator>,
) {
    crate::stack::grow_if_short(|| match tree {
        SetOpTree::Leaf(op) => out.push(op),
        SetOpTree::Node { left, right, .. } => {
            union_all_branches(left, out);
            union_all_branches(right, out);
        },
    });
}

/// Streams a `UNION ALL`: each branch in turn, row by row (see [`stream_op`]).
struct UnionAllSource<'a> {
    /// The branches not started yet.
    branches: std::vec::IntoIter<&'a PhysicalOperator>,
    /// The branch being read.
    current: Option<Box<dyn RowSource + 'a>>,
    engine: &'a dyn StorageEngine,
    txn: TxnId,
    /// The rows of the CTEs the operation computes once, bound while its branches are read.
    _bound: Vec<super::recursive::WorkingSetGuard>,
}

impl RowSource for UnionAllSource<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        loop {
            if let Some(current) = self.current.as_mut() {
                if let Some(row) = current.try_next()? {
                    return Ok(Some(row));
                }
                self.current = None;
            }
            let Some(next) = self.branches.next() else {
                return Ok(None);
            };
            self.current = Some(stream_op(next, self.engine, self.txn)?);
        }
    }
}

/// Build the streaming hash-join source over an already-collected build side (the caller
/// materialized it via `execute_op`, or budget-bounded it through the grace build phase), index
/// it, and stream the probe (left) side.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors the HashJoin operator's own field set; bundling would just rename the arms"
)]
fn open_hash_join_source<'a>(
    left: &'a PhysicalOperator,
    right_rows: Vec<Row>,
    keys: &'a [crate::planner::HashKey],
    residual: Option<TypedExpr>,
    kind: ast::JoinKind,
    left_width: usize,
    right_width: usize,
    coalesce_pairs: &'a [(usize, usize)],
    engine: &'a dyn StorageEngine,
    txn: TxnId,
) -> Result<Box<dyn RowSource + 'a>, Error> {
    let table = super::join::JoinIndex::build_right(&right_rows, keys, left_width)?;
    let right_matched = vec![false; right_rows.len()];
    Ok(Box::new(HashJoinSource {
        left: stream_op(left, engine, txn)?,
        right_rows,
        table,
        keys,
        residual,
        kind,
        left_width,
        right_width,
        coalesce_pairs,
        right_matched,
        pending: std::collections::VecDeque::new(),
        drain_at: None,
    }))
}

/// The gate: materialize and return the LEFT input as the build side iff the flip is
/// safe and decisively profitable. Gates: INNER kind (no unmatched bookkeeping on either side);
/// no `USING`/`NATURAL` merge; both inputs scan exactly one table and it is the SAME analyzed
/// table (the self-join shape — the one case the single-table cost context resolves both sides
/// of); the left's post-filter estimate is finite, non-zero, at most a quarter of the right's,
/// and small in absolute terms (a stale estimate stays bounded). `None` = keep the default
/// build-right path.
fn left_build_rows(
    left: &PhysicalOperator,
    right: &PhysicalOperator,
    kind: ast::JoinKind,
    coalesce_pairs: &[(usize, usize)],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<Vec<Row>>, Error> {
    /// The absolute build-size cap: past this, the flip's estimate risk outweighs its win.
    const MAX_LEFT_BUILD_EST: f64 = 100_000.0;

    if !matches!(kind, ast::JoinKind::Inner) || !coalesce_pairs.is_empty() {
        return Ok(None);
    }
    let (Some(lt), Some(rt)) = (single_subtree_table(left), single_subtree_table(right)) else {
        return Ok(None);
    };
    if lt.id != rt.id {
        return Ok(None);
    }
    let Some(stats) = engine.table_stats(lt.id)? else {
        return Ok(None);
    };
    let ctx = super::cost::ScanStats::new(lt, &stats);
    let est_left = super::cost::estimate_rows(left, Some(&ctx));
    let est_right = super::cost::estimate_rows(right, Some(&ctx));
    if !(est_left.is_finite()
        && est_right.is_finite()
        && est_left > 0.0
        && est_left * 4.0 <= est_right
        && est_left <= MAX_LEFT_BUILD_EST)
    {
        return Ok(None);
    }
    // Observability for perf verification (RUST_LOG=debug): which joins actually flipped.
    tracing::debug!(est_left, est_right, "hash join: left-build flip");
    Ok(Some(execute_op(left, engine, txn)?))
}

/// The lone table an operator subtree scans, or `None` for zero or several.
pub(super) fn single_subtree_table(op: &PhysicalOperator) -> Option<&TableSchema> {
    let mut found = None;
    let mut count = 0usize;
    super::collect_scan_tables(op, &mut found, &mut count);
    if count == 1 { found } else { None }
}

/// The left-build streaming hash join (INNER only): the small LEFT side is materialized
/// and indexed; the big RIGHT side streams as the probe, each match emitting `[left ++ right]`
/// — the planned column order, so nothing downstream changes. Peak memory is O(left + output)
/// instead of O(right).
struct HashJoinLeftBuildSource<'a> {
    right: Box<dyn RowSource + 'a>,
    left_rows: Vec<Row>,
    table: super::join::JoinIndex,
    keys: &'a [crate::planner::HashKey],
    residual: Option<TypedExpr>,
    left_width: usize,
    /// Output rows produced by the current probe row, drained before the next pull.
    pending: std::collections::VecDeque<Row>,
    /// Reused probe scratch: the NULL prefix stays, only the right portion refreshes —
    /// this loop runs once per row of the BIG side, the whole reason the flip exists.
    padded: Row,
    pulled: u64,
}

impl RowSource for HashJoinLeftBuildSource<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        loop {
            if let Some(row) = self.pending.pop_front() {
                return Ok(Some(row));
            }
            let Some(right_row) = self.right.try_next()? else {
                return Ok(None);
            };
            // Cooperative cancellation at probe-row granularity, amortized.
            self.pulled += 1;
            if self.pulled.is_multiple_of(1024) {
                crate::cancel::check()?;
            }
            // Right-key expressions reference joined ordinals `>= left_width`; the index shifts
            // the bare probe row into the reused `padded` scratch when its path needs that.
            let Some(indices) =
                self.table
                    .probe_right(self.keys, &right_row, self.left_width, &mut self.padded)?
            else {
                continue;
            };
            for &index in indices {
                let Some(left_row) = self.left_rows.get(index) else {
                    continue;
                };
                let mut joined = left_row.clone();
                joined.extend(right_row.iter().cloned());
                if super::join::residual_passes(self.residual.as_ref(), &joined)? {
                    self.pending.push_back(joined);
                }
            }
        }
    }
}

/// Streams a hash join's output. Emission order is **identical** to
/// [`super::join::run_hash_join`]: for each probe (left) row, its matches in build-index order,
/// then the NULL-padded row for an unmatched LEFT/FULL probe; once the probe side is exhausted,
/// the unmatched build rows for RIGHT/FULL in build order. `USING` coalescing applies per row on
/// emission, exactly as the materializing arm's whole-result pass does.
/// A nested-loop join over a collected inner side and a streamed outer side: the same rows, in the
/// same order, as `run_nested_loop_join` over both collected, produced one at a time.
struct NestedLoopJoinSource<'a> {
    left: Box<dyn RowSource + 'a>,
    right_rows: Vec<Row>,
    /// What the inner side takes of the work memory and the shares while it is held.
    _held: super::spill::MemBudget,
    predicate: TypedExpr,
    kind: ast::JoinKind,
    left_width: usize,
    right_width: usize,
    coalesce_pairs: &'a [(usize, usize)],
    right_matched: Vec<bool>,
    /// The outer row being joined, the inner row to try next, and whether any matched it yet.
    current: Option<Row>,
    next_right: usize,
    left_matched: bool,
    /// `Some(cursor)` once the outer side is exhausted: the RIGHT/FULL unmatched-inner drain.
    drain_at: Option<usize>,
    /// Inner rows tried, so a long inner loop polls for a cancel every 1024 of them.
    steps: u32,
}

impl NestedLoopJoinSource<'_> {
    /// A joined row with its `USING`/`NATURAL` columns merged, as `merge_join_using_columns` does.
    fn coalesced(&self, mut row: Row) -> Row {
        for &(left, right) in self.coalesce_pairs {
            if matches!(row.get(left), Some(ast::Value::Null))
                && let Some(value) = row.get(right).cloned()
                && let Some(slot) = row.get_mut(left)
            {
                *slot = value;
            }
        }
        row
    }

    /// The next joined row of the current outer row, or its NULL-padded row when it matched none
    /// and the join keeps it; `None` once the outer row is done.
    fn next_of_current(&mut self) -> Result<Option<Row>, Error> {
        let Some(left_row) = &self.current else {
            return Ok(None);
        };
        while let Some(right_row) = self.right_rows.get(self.next_right) {
            let at = self.next_right;
            self.next_right += 1;
            self.steps = self.steps.wrapping_add(1);
            if self.steps.is_multiple_of(1024) {
                crate::cancel::check()?;
            }
            let mut joined = left_row.clone();
            joined.extend(right_row.iter().cloned());
            if matches!(
                eval::eval(&self.predicate, &joined)?,
                ast::Value::Bool(true)
            ) {
                self.left_matched = true;
                if let Some(matched) = self.right_matched.get_mut(at) {
                    *matched = true;
                }
                return Ok(Some(joined));
            }
        }
        let keep_unmatched = matches!(self.kind, ast::JoinKind::Left | ast::JoinKind::Full);
        let unmatched = !self.left_matched;
        let Some(mut left_row) = self.current.take() else {
            return Ok(None);
        };
        if keep_unmatched && unmatched {
            left_row.extend(std::iter::repeat_n(ast::Value::Null, self.right_width));
            return Ok(Some(left_row));
        }
        Ok(None)
    }
}

impl RowSource for NestedLoopJoinSource<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        loop {
            if self.current.is_some() {
                if let Some(row) = self.next_of_current()? {
                    return Ok(Some(self.coalesced(row)));
                }
                continue;
            }
            if let Some(cursor) = self.drain_at {
                // Outer side exhausted: RIGHT/FULL emits each unmatched inner row NULL-padded on
                // the left, in inner order (same tail as the materializing join).
                let mut i = cursor;
                while let Some(&matched) = self.right_matched.get(i) {
                    if matched {
                        i += 1;
                        continue;
                    }
                    let Some(right_row) = self.right_rows.get(i) else {
                        break;
                    };
                    let mut joined: Row = vec![ast::Value::Null; self.left_width];
                    joined.extend(right_row.iter().cloned());
                    self.drain_at = Some(i + 1);
                    return Ok(Some(self.coalesced(joined)));
                }
                self.drain_at = Some(i);
                return Ok(None);
            }
            // Cooperative cancellation at each outer row, as the materializing join polls.
            crate::cancel::check()?;
            match self.left.try_next()? {
                Some(left_row) => {
                    self.current = Some(left_row);
                    self.next_right = 0;
                    self.left_matched = false;
                },
                None if matches!(self.kind, ast::JoinKind::Right | ast::JoinKind::Full) => {
                    self.drain_at = Some(0);
                },
                None => return Ok(None),
            }
        }
    }
}

/// A lateral join over a streamed left side: the right side is run for one left row at a time, with
/// that row bound as its outer row, as `run_lateral_join` runs it, and the joined rows handed on as
/// they are made.
struct LateralJoinSource<'a> {
    left: Box<dyn RowSource + 'a>,
    right: &'a PhysicalOperator,
    predicate: TypedExpr,
    keep_unmatched_left: bool,
    right_width: usize,
    engine: &'a dyn StorageEngine,
    txn: TxnId,
    /// The left row being joined, the rest of its right side's rows, and whether any matched it.
    current: Option<Row>,
    right_rows: std::vec::IntoIter<Row>,
    left_matched: bool,
}

impl RowSource for LateralJoinSource<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        loop {
            if let Some(left_row) = &self.current {
                for right_row in self.right_rows.by_ref() {
                    let mut joined = left_row.clone();
                    joined.extend(right_row);
                    if matches!(
                        eval::eval(&self.predicate, &joined)?,
                        ast::Value::Bool(true)
                    ) {
                        self.left_matched = true;
                        return Ok(Some(joined));
                    }
                }
                let unmatched = !self.left_matched;
                if let Some(mut left_row) = self.current.take()
                    && self.keep_unmatched_left
                    && unmatched
                {
                    left_row.extend(std::iter::repeat_n(ast::Value::Null, self.right_width));
                    return Ok(Some(left_row));
                }
                continue;
            }
            // Cooperative cancellation at each left row, as the materializing join polls.
            crate::cancel::check()?;
            let Some(left_row) = self.left.try_next()? else {
                return Ok(None);
            };
            // Bind the left row so the right side's outer references read it, and run the right
            // side for it alone; the guard pops the binding before the next.
            let right_rows = {
                let _outer = eval::bind_outer_row(left_row.clone());
                super::ops::collect_within_work_mem(self.right, self.engine, self.txn)?
            };
            self.right_rows = right_rows.into_iter();
            self.current = Some(left_row);
            self.left_matched = false;
        }
    }
}

struct HashJoinSource<'a> {
    left: Box<dyn RowSource + 'a>,
    right_rows: Vec<Row>,
    table: super::join::JoinIndex,
    keys: &'a [crate::planner::HashKey],
    residual: Option<TypedExpr>,
    kind: ast::JoinKind,
    left_width: usize,
    right_width: usize,
    coalesce_pairs: &'a [(usize, usize)],
    right_matched: Vec<bool>,
    /// Output rows produced by the current probe row, drained before the next pull.
    pending: std::collections::VecDeque<Row>,
    /// `Some(cursor)` once the probe side is exhausted — the RIGHT/FULL unmatched-build drain.
    drain_at: Option<usize>,
}

impl HashJoinSource<'_> {
    /// Probe one left row against the build index, queueing its output rows — the per-probe body
    /// of `run_hash_join`, verbatim in effect.
    fn probe(&mut self, left_row: &Row) -> Result<(), Error> {
        // Detach the match list from the table borrow so the matched-flags can be set below.
        let indices: Vec<usize> = self
            .table
            .probe_left(self.keys, left_row)?
            .cloned()
            .unwrap_or_default();
        let mut matched = false;
        for index in indices {
            let Some(right_row) = self.right_rows.get(index) else {
                continue;
            };
            let mut joined = left_row.clone();
            joined.extend(right_row.iter().cloned());
            if super::join::residual_passes(self.residual.as_ref(), &joined)? {
                self.pending.push_back(joined);
                matched = true;
                if let Some(flag) = self.right_matched.get_mut(index) {
                    *flag = true;
                }
            }
        }
        if matches!(self.kind, ast::JoinKind::Left | ast::JoinKind::Full) && !matched {
            let mut joined = left_row.clone();
            joined.extend(std::iter::repeat_n(ast::Value::Null, self.right_width));
            self.pending.push_back(joined);
        }
        Ok(())
    }

    /// Apply the `USING` coalesce pairs to one output row (the per-row form of
    /// [`super::join::merge_join_using_columns`]).
    fn coalesced(&self, row: Row) -> Row {
        if self.coalesce_pairs.is_empty() {
            return row;
        }
        super::join::merge_join_using_columns(vec![row], self.coalesce_pairs)
            .pop()
            .unwrap_or_default()
    }
}

impl RowSource for HashJoinSource<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        loop {
            if let Some(row) = self.pending.pop_front() {
                return Ok(Some(self.coalesced(row)));
            }
            if let Some(cursor) = self.drain_at {
                // Probe side exhausted: RIGHT/FULL emits each unmatched build row NULL-padded on
                // the left, in build order (same tail as the materializing join).
                let mut i = cursor;
                while let Some(&matched) = self.right_matched.get(i) {
                    if matched {
                        i += 1;
                        continue;
                    }
                    let Some(right_row) = self.right_rows.get(i) else {
                        break;
                    };
                    let mut joined: Row = vec![ast::Value::Null; self.left_width];
                    joined.extend(right_row.iter().cloned());
                    self.drain_at = Some(i + 1);
                    return Ok(Some(self.coalesced(joined)));
                }
                self.drain_at = Some(i);
                return Ok(None);
            }
            match self.left.try_next()? {
                Some(left_row) => self.probe(&left_row)?,
                None if matches!(self.kind, ast::JoinKind::Right | ast::JoinKind::Full) => {
                    self.drain_at = Some(0);
                },
                None => return Ok(None),
            }
        }
    }
}
