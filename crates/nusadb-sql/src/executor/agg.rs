//! Aggregation operators: `GroupBy` / `GROUPING SETS` and scalar aggregates,
//! plus the per-call accumulator and its finalization.
//!
//! Hoisted verbatim out of `executor/ops.rs` (ADR 007 §4.6 deviation cleanup).
//! Siblings resolve via `use super::*`.
#![allow(clippy::wildcard_imports)]

use super::*;

thread_local! {
    /// How many statistics-routed direct hash folds ran under a spill budget — pins assert on
    /// it so a silently re-routed plan can never make an equivalence test vacuous.
    static STATS_HASH_AGG_RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many statistics-routed direct hash folds have run under a spill budget on this thread.
#[must_use]
pub fn stats_hash_agg_count() -> u64 {
    STATS_HASH_AGG_RUNS.with(std::cell::Cell::get)
}

/// Note one statistics-routed direct hash fold (see [`stats_hash_agg_count`]).
pub(super) fn note_stats_hash_agg() {
    STATS_HASH_AGG_RUNS.with(|c| c.set(c.get() + 1));
}

/// A grouped aggregate under a work memory. When every aggregate keeps a state of a fixed size,
/// the input is folded by hash as it streams, into the groups the work memory holds
/// ([`folded_then_sorted`]). Otherwise the input is collected up to the budget and, when it ends
/// within it, folded by hash, which serves a small input fastest; an input that outgrows the
/// budget goes, the rows collected first, to the sort-based fold, which holds one group at a time.
pub(super) fn bounded_group_aggregate<'a>(
    input: &PhysicalOperator,
    group_keys: &'a [TypedExpr],
    calls: &'a [AggregateCall],
    config: &super::spill::SpillConfig,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Box<dyn super::stream::RowSource + 'a>, Error> {
    let child = super::stream::stream_op(input, engine, txn)?;
    if calls.iter().all(keeps_fixed_size_state) {
        return folded_then_sorted(child, group_keys, calls, config);
    }
    match super::stream::hold_within(child, config.threshold_bytes, 1)? {
        super::stream::Held::All(held, budget) => {
            let mut source = super::stream::Materialized(held.into_iter());
            let rows = run_group_aggregate_streamed(&mut source, group_keys, calls)?;
            Ok(Box::new(super::stream::Holding {
                inner: Box::new(super::stream::Materialized(rows.into_iter())),
                budget,
            }))
        },
        super::stream::Held::Overflow(mut rest) => {
            let order: Vec<crate::planner::OrderByKey> = group_keys
                .iter()
                .map(|expr| crate::planner::OrderByKey {
                    expr: expr.clone(),
                    ascending: true,
                    nulls: ast::NullOrdering::Default,
                })
                .collect();
            let sorted = super::spill_sort::sorted_rows(rest.as_mut(), &order, config)?;
            Ok(Box::new(SortedGroups::over(
                sorted,
                std::borrow::Cow::Borrowed(group_keys),
                calls,
            )))
        },
    }
}

/// What the groups of a hash fold on the vectorized path hold of the work memory and the shares,
/// when spilling is configured: a group past them is refused ([`GroupBudget::admit`]), and the
/// statement goes on the row path, which spills.
pub(crate) struct GroupBudget {
    budget: super::spill::MemBudget,
    per_group: usize,
}

impl GroupBudget {
    /// The budget for groups of `calls` aggregates, or `None` when spilling is not configured (the
    /// groups are then held whatever their number).
    pub(crate) fn new(calls: usize) -> Option<Self> {
        super::spill::spill_config().map(|config| Self {
            budget: super::spill::MemBudget::new(config.threshold_bytes),
            per_group: group_state_bytes(calls),
        })
    }

    /// Whether one more group of `key` fits.
    pub(crate) fn admit(&mut self, key: &Row) -> bool {
        self.budget
            .admit_bytes(super::ops::row_bytes(key).saturating_add(self.per_group))
    }

    /// The refusal of a group that does not fit, which sends the statement to the row path.
    pub(crate) fn refused() -> Error {
        Error::Coded {
            message: "the groups of an aggregate passed the work memory".to_owned(),
            sqlstate: "53200",
        }
    }
}

/// Whether `call` keeps a state of the same size whatever rows it folds: a count, a sum, an
/// average, a statistic or a boolean or bitwise fold, or the minimum or maximum of a type whose
/// values hold no heap, none of them `DISTINCT`, ordered or ordered-set.
pub(crate) fn keeps_fixed_size_state(call: &AggregateCall) -> bool {
    use crate::ast::AggregateFunc as F;
    if call.distinct
        || !call.order_by.is_empty()
        || !call.ordered_set_keys.is_empty()
        || !call.hypothetical_args.is_empty()
        || call.fraction.is_some()
    {
        return false;
    }
    match call.func {
        F::Min | F::Max => call.arg.as_ref().is_some_and(|arg| {
            matches!(
                arg.ty.physical(),
                ColumnType::Bool
                    | ColumnType::SmallInt
                    | ColumnType::Int
                    | ColumnType::BigInt
                    | ColumnType::Float
                    | ColumnType::Real
                    | ColumnType::Numeric { .. }
                    | ColumnType::Date
                    | ColumnType::Time
                    | ColumnType::Timestamp
                    | ColumnType::TimestampTz
                    | ColumnType::Interval
                    | ColumnType::Uuid
            )
        }),
        F::Count
        | F::Sum
        | F::Avg
        | F::BoolAnd
        | F::BoolOr
        | F::BitAnd
        | F::BitOr
        | F::BitXor
        | F::Stddev
        | F::StddevPop
        | F::Variance
        | F::VarPop
        | F::Corr
        | F::CovarPop
        | F::CovarSamp
        | F::RegrCount
        | F::RegrAvgx
        | F::RegrAvgy
        | F::RegrSxx
        | F::RegrSyy
        | F::RegrSxy
        | F::RegrSlope
        | F::RegrIntercept => true,
        _ => false,
    }
}

/// The most a hash fold of aggregates of a fixed-size state holds of groups before it sorts the
/// rows of the others (see [`folded_then_sorted`]).
const HELD_GROUPS_BYTES: usize = 16 << 20;

/// What such a fold keeps of its first rows, to sort them all should its groups fill first.
const KEPT_ROWS_BYTES: usize = 16 << 20;

/// After this many rows, such a fold whose rows opened a new group for more than half of them sorts
/// every row instead.
const EARLY_ROWS: usize = 8192;

/// What holding one more group costs beside its key: its accumulators, its place among the
/// groups and in their index.
const fn group_state_bytes(calls: usize) -> usize {
    calls * std::mem::size_of::<Acc>()
        + std::mem::size_of::<(Vec<ast::Value>, Vec<Acc>)>()
        + std::mem::size_of::<(u64, Vec<usize>)>()
        + 2 * std::mem::size_of::<usize>()
}

/// The hash fold of [`bounded_group_aggregate`] for aggregates of a fixed-size state: each row of
/// the streamed input is folded into its group, and a new group is made while the groups fit
/// [`HELD_GROUPS_BYTES`], the work memory and the shares.
///
/// The first rows are kept beside the groups while they fit [`KEPT_ROWS_BYTES`]. Should the groups
/// fill while those rows are still kept, or should more than half of the first [`EARLY_ROWS`] rows
/// open a new group (the input repeats its groups little), the groups are let go and every row is
/// sorted, spilling past the work memory, and folded a group at a time: the sort folds such an
/// input faster than random places of memory do. Once the kept rows pass that
/// size they are let go and the groups stay: when they fill, they go on folding their own rows, and
/// the rows of every other group are sorted and folded from the sort, the held groups first in the
/// output. A group is folded in one place only, so each result is the one a fold over the whole
/// input gives, and the input is read once.
fn folded_then_sorted<'a>(
    mut child: Box<dyn super::stream::RowSource + '_>,
    group_keys: &'a [TypedExpr],
    calls: &'a [AggregateCall],
    config: &super::spill::SpillConfig,
) -> Result<Box<dyn super::stream::RowSource + 'a>, Error> {
    let mut groups = GroupIndex::new();
    let mut budget = super::spill::MemBudget::new(config.threshold_bytes.min(HELD_GROUPS_BYTES));
    let per_group = group_state_bytes(calls.len());
    let mut kept: Option<(Vec<Row>, super::spill::MemBudget)> = Some((
        Vec::new(),
        super::spill::MemBudget::new(config.threshold_bytes.min(KEPT_ROWS_BYTES)),
    ));
    let order = || -> Vec<crate::planner::OrderByKey> {
        group_keys
            .iter()
            .map(|expr| crate::planner::OrderByKey {
                expr: expr.clone(),
                ascending: true,
                nulls: ast::NullOrdering::Default,
            })
            .collect()
    };
    while let Some(row) = child.try_next()? {
        let key = group_keys
            .iter()
            .map(|k| eval_arg(k, &row))
            .collect::<Result<Vec<_>, _>>()?;
        // An input that opens a new group for most of its first rows repeats its groups little:
        // it is sorted from the start, as when its groups fill the memory held for them.
        let repeats_little = kept
            .as_ref()
            .is_some_and(|(rows, _)| rows.len() == EARLY_ROWS && groups.len() > EARLY_ROWS / 2);
        let found = if repeats_little {
            Err(key)
        } else {
            groups.find_or_admit(key, calls.len(), |key| {
                budget.admit_bytes(super::ops::row_bytes(key).saturating_add(per_group))
            })
        };
        let Ok(at) = found else {
            if let Some((rows, _kept_budget)) = kept.take() {
                drop(groups);
                drop(budget);
                let mut all = super::stream::HeldThenRest::new(rows, row, child);
                let sorted = super::spill_sort::sorted_rows(&mut all, &order(), config)?;
                return Ok(Box::new(SortedGroups::over(
                    sorted,
                    std::borrow::Cow::Borrowed(group_keys),
                    calls,
                )));
            }
            let mut others = OtherGroups {
                first: Some(row),
                rest: child,
                groups: &mut groups,
                group_keys,
                calls,
            };
            let sorted = super::spill_sort::sorted_rows(&mut others, &order(), config)?;
            return Ok(Box::new(super::stream::Holding {
                inner: Box::new(HeldThenSorted {
                    held: finish_groups(groups, calls)?.into_iter(),
                    sorted: SortedGroups::over(
                        sorted,
                        std::borrow::Cow::Borrowed(group_keys),
                        calls,
                    ),
                }),
                budget,
            }));
        };
        if let Some(accs) = groups.accs_at(at) {
            accumulate_row(accs, calls, &row)?;
        }
        if let Some((rows, kept_budget)) = &mut kept {
            if kept_budget.admit(&row) {
                rows.push(row);
            } else {
                kept = None;
            }
        }
    }
    drop(kept);
    Ok(Box::new(super::stream::Holding {
        inner: Box::new(super::stream::Materialized(
            finish_groups(groups, calls)?.into_iter(),
        )),
        budget,
    }))
}

/// The output rows of `groups`: each key followed by its aggregates' values.
fn finish_groups(groups: GroupIndex, calls: &[AggregateCall]) -> Result<Vec<Row>, Error> {
    let states = groups.into_states();
    let mut out = Vec::with_capacity(states.len());
    for (key, accs) in states {
        let mut out_row = key;
        for (acc, call) in accs.into_iter().zip(calls) {
            out_row.push(finalize_aggregate(acc, call)?);
        }
        out.push(out_row);
    }
    Ok(out)
}

/// The rest of a hash fold's input once its groups fill the work memory: a row of a group held is
/// folded into it, and every other row passed on.
struct OtherGroups<'g, 'r, 'a> {
    first: Option<Row>,
    rest: Box<dyn super::stream::RowSource + 'r>,
    groups: &'g mut GroupIndex,
    group_keys: &'a [TypedExpr],
    calls: &'a [AggregateCall],
}

impl super::stream::RowSource for OtherGroups<'_, '_, '_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        if let Some(row) = self.first.take() {
            return Ok(Some(row));
        }
        while let Some(row) = self.rest.try_next()? {
            let key = self
                .group_keys
                .iter()
                .map(|k| eval_arg(k, &row))
                .collect::<Result<Vec<_>, _>>()?;
            let Some(at) = self.groups.find(&key) else {
                return Ok(Some(row));
            };
            if let Some(accs) = self.groups.accs_at(at) {
                accumulate_row(accs, self.calls, &row)?;
            }
        }
        Ok(None)
    }
}

/// The groups a hash fold held, then the ones its sort folded.
struct HeldThenSorted<'a> {
    held: std::vec::IntoIter<Row>,
    sorted: SortedGroups<'a>,
}

impl super::stream::RowSource for HeldThenSorted<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        match self.held.next() {
            Some(row) => Ok(Some(row)),
            None => self.sorted.try_next(),
        }
    }
}

/// The sort-based fold of [`bounded_group_aggregate`]: one row per group, folded as the sorted
/// input streams past.
pub(super) struct SortedGroups<'a> {
    sorted: super::spill_sort::SortedInput,
    group_keys: std::borrow::Cow<'a, [TypedExpr]>,
    calls: &'a [AggregateCall],
    /// The group being folded: its key and its accumulators.
    current: Option<(Vec<ast::Value>, Vec<Acc>)>,
}

impl<'a> SortedGroups<'a> {
    /// Fold `sorted`, already ordered so equal `group_keys` are adjacent, group by group.
    pub(super) const fn over(
        sorted: super::spill_sort::SortedInput,
        group_keys: std::borrow::Cow<'a, [TypedExpr]>,
        calls: &'a [AggregateCall],
    ) -> Self {
        Self {
            sorted,
            group_keys,
            calls,
            current: None,
        }
    }

    /// The finished output row of one group: its key followed by each aggregate's value.
    fn finish(&self, (key, accs): (Vec<ast::Value>, Vec<Acc>)) -> Result<Row, Error> {
        let mut out_row = key;
        for (acc, call) in accs.into_iter().zip(self.calls) {
            out_row.push(finalize_aggregate(acc, call)?);
        }
        Ok(out_row)
    }
}

impl super::stream::RowSource for SortedGroups<'_> {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        while let Some(row) = self.sorted.try_next()? {
            let key = self
                .group_keys
                .iter()
                .map(|k| eval_arg(k, &row))
                .collect::<Result<Vec<_>, _>>()?;
            let finished = match &self.current {
                Some((prev, _)) if group_keys_equal(prev, &key) => None,
                // Group boundary: the row opens the next group and the previous one is done.
                _ => self
                    .current
                    .replace((key, vec![Acc::default(); self.calls.len()])),
            };
            if let Some((_, accs)) = &mut self.current {
                accumulate_row(accs, self.calls, &row)?;
            }
            if let Some(group) = finished {
                return self.finish(group).map(Some);
            }
        }
        self.current
            .take()
            .map(|group| self.finish(group))
            .transpose()
    }
}

/// Multi-grouping-set aggregation over a **pulled row stream** (/ the
/// residual): one pass over the input, folding every row into per-set per-group accumulators —
/// memory O(Σ groups per set) instead of O(input), so a `ROLLUP`/`CUBE` over millions of rows no
/// longer materializes the scan. Within a set, groups are emitted in first-seen order and each
/// group's rows fold in input order; the emitted row keeps the full
/// `[group keys ++ aggregate results]` width, with `NULL` in every key column the set does not
/// group by — exactly the materializing version's output. A linear group search (mirroring
/// [`run_group_aggregate_streamed`]) keeps each set order-stable; a hash group-by is a shared
/// perf follow-up.
///
/// # Errors
/// Propagates streaming, key-evaluation, and aggregate-evaluation errors.
pub(super) fn run_grouping_sets_aggregate_streamed(
    source: &mut dyn super::stream::RowSource,
    group_keys: &[TypedExpr],
    grouping_sets: &[Vec<usize>],
    calls: &[AggregateCall],
) -> Result<Vec<Row>, Error> {
    // Per set: the key expressions it groups by (a subset of `group_keys`) and its group states.
    let active: Vec<Vec<&TypedExpr>> = grouping_sets
        .iter()
        .map(|set| set.iter().filter_map(|&i| group_keys.get(i)).collect())
        .collect();
    let mut per_set: Vec<GroupIndex> = grouping_sets.iter().map(|_| GroupIndex::new()).collect();
    while let Some(row) = source.try_next()? {
        for (exprs, groups) in active.iter().zip(&mut per_set) {
            let key = exprs
                .iter()
                .map(|expr| eval_arg(expr, &row))
                .collect::<Result<Vec<_>, _>>()?;
            let at = groups.find_or_create(key, calls.len());
            if let Some(accs) = groups.accs_at(at) {
                accumulate_row(accs, calls, &row)?;
            }
        }
    }
    let mut out = Vec::new();
    for (set, groups) in grouping_sets.iter().zip(per_set) {
        let mut groups = groups.states;
        // A set with no rows still yields the grand-total row when it groups by
        // nothing (e.g. the `()` set of ROLLUP/CUBE), matching scalar aggregation.
        if groups.is_empty() && set.is_empty() {
            groups.push((Vec::new(), vec![Acc::default(); calls.len()]));
        }
        for (active_key, accs) in groups {
            // Lay the active key values back into their full-width slots; absent
            // columns stay `NULL`.
            let mut out_row = vec![ast::Value::Null; group_keys.len()];
            for (&slot, value) in set.iter().zip(active_key) {
                if let Some(cell) = out_row.get_mut(slot) {
                    *cell = value;
                }
            }
            for (acc, call) in accs.into_iter().zip(calls) {
                out_row.push(finalize_aggregate(acc, call)?);
            }
            // GROUPING(...): its value is a function of *this* set, not the folded rows, so
            // overwrite each GROUPING slot with the bitmask for the keys it names. Aggregate slot `ci`
            // lives at `group_keys.len() + ci` in the `[keys ++ aggregates]` row.
            for (ci, call) in calls.iter().enumerate() {
                if matches!(call.func, ast::AggregateFunc::Grouping)
                    && let Some(cell) = out_row.get_mut(group_keys.len() + ci)
                {
                    *cell = ast::Value::Int(grouping_mask(&call.grouping_args, set));
                }
            }
            out.push(out_row);
        }
    }
    Ok(out)
}

/// Compute the `GROUPING(arg, ...)` bitmask for one super-aggregate row. `grouping_args` are
/// the `group_keys` indices the call names (leftmost = most-significant bit); `active` are the key
/// indices this grouping set still groups by. A bit is `1` when its key was *grouped away* (not in
/// `active`), `0` when present — so `GROUPING(a, b)` over the set `{a}` yields `0b01` = `1`.
pub(super) fn grouping_mask(grouping_args: &[usize], active: &[usize]) -> i64 {
    let n = grouping_args.len();
    let mut mask = 0i64;
    for (pos, key_idx) in grouping_args.iter().enumerate() {
        if !active.contains(key_idx) {
            // Leftmost argument is the highest bit: shift by (n - 1 - pos).
            mask |= 1i64 << (n - 1 - pos);
        }
    }
    mask
}

/// Fold one group of rows into a single result row, one value per aggregate
/// call. Used for both the whole input (scalar aggregate) and per-group
/// (`GROUP BY`). NULL handling follows SQL: `COUNT(*)` counts every row, every
/// other aggregate skips NULL arguments; an empty group gives `COUNT = 0` and
/// `NULL` for everything else.
#[allow(
    clippy::cast_precision_loss,
    reason = "AVG divides an i64 count into the f64 sum — the count→f64 widening is inherently lossy and intended"
)]
/// One accumulator per aggregate call, walked in lockstep with `calls` via `zip`.
#[derive(Default, Clone)]
pub(crate) struct Acc {
    /// The bytes the values an aggregate collects hold (`array_agg`, `json_agg`, `string_agg`,
    /// `json_object_agg`, the ordered-set and hypothetical-set aggregates), with the room the
    /// vectors collecting them grow by, held of the server's share (see [`Acc::collect`]).
    collected: super::spill::CollectHold,
    /// The size of the value the aggregate makes of them: what they hold, without that room and
    /// without their places in it beyond a number's size (see [`content_bytes`]).
    collected_size: usize,
    count: i64,
    sum: f64,
    // Exact running sum for integer SUM: `SUM(Int)` must not lose precision through
    // f64 (wrong result past 2^53). `sum` (f64) is kept for AVG, which is fractional anyway.
    int_sum: i128,
    // Exact running sum for NUMERIC SUM/AVG; `None` until a numeric value is seen.
    dec_sum: Option<crate::numeric::Decimal>,
    // Running field-wise sum for an INTERVAL SUM/AVG, and whether it overflowed (reported when the
    // aggregate is finalized, so an overflowing group errors instead of wrapping).
    iv_sum: crate::interval::Interval,
    iv_overflow: bool,
    min: Option<ast::Value>,
    max: Option<ast::Value>,
    // MIN/MAX keep the first of equal values they meet (`1.0` and `1.00` compare equal); a fold
    // that meets the rows in reverse sets this so the last one met, the earliest row, wins.
    later_ties_win: bool,
    any_seen: bool,
    // For `DISTINCT` aggregates: the non-`NULL` argument values already folded into this
    // accumulator, bucketed by [`distinct_hash`] so a duplicate is found in O(1) amortized instead of
    // an O(n) scan of every prior value (the old `Vec` made `COUNT(DISTINCT)` O(n²)). The
    // hash only has to satisfy "compare-equal ⇒ same bucket"; correctness is still decided by
    // [`eval::compare`] within the bucket, so a hash collision costs a comparison, never correctness.
    // Empty (and unused) for non-DISTINCT calls.
    distinct_seen: std::collections::HashMap<u64, Vec<ast::Value>>,
    // The estimated bytes `distinct_seen` holds, and the most it may hold before the values after
    // wait on disk: `None` until the first value, `Some(0)` when they never do.
    distinct_bytes: usize,
    distinct_limit: Option<usize>,
    // For STRING_AGG without ORDER BY: the result as it grows, so the values are not each held
    // until the end. `None` until the first value.
    text: Option<String>,
    // A DISTINCT aggregate's values past its work memory (see [`DeferredDistinct`]); `None` until
    // `distinct_seen` outgrows the budget with spill-to-disk configured.
    deferred: Option<std::sync::Arc<std::sync::Mutex<Option<DeferredDistinct>>>>,
    // For ordered-set aggregates (PERCENTILE_CONT/DISC, MODE): every non-`NULL` ordering
    // value in the group, sorted at finalization. Empty (and unused) for other aggregates.
    ordered_values: Vec<ast::Value>,
    // For hypothetical-set aggregates (RANK/DENSE_RANK/PERCENT_RANK/CUME_DIST): the ORDER BY key
    // tuple of each collected row, in input order. A `NULL` key is kept (counted in `n`) and ordered
    // by its key's `NULLS FIRST`/`LAST` placement. Empty (and unused) for every other aggregate.
    ordered_key_tuples: Vec<Vec<ast::Value>>,
    // For ARRAY_AGG: every collected value in input order, NULLs included (unlike the other
    // aggregates, which skip NULL). Empty (and unused) for other aggregates. JSON_OBJECT_AGG also
    // uses this for the per-row VALUE, paired positionally with `object_keys`.
    array_items: Vec<ast::Value>,
    // For JSON_OBJECT_AGG: the per-row KEY, paired positionally with the value in `array_items`.
    // Empty (and unused) for other aggregates.
    object_keys: Vec<ast::Value>,
    // For ARRAY_AGG / STRING_AGG with `ORDER BY`: the evaluated sort-key tuple for each
    // value in `array_items`, in the same order. Empty (and unused) when the call has no `ORDER BY`.
    agg_sort_keys: Vec<Vec<ast::Value>>,
    // For STDDEV/VARIANCE: the running sum of squares (`sum` holds the running sum, `count` the n).
    sum_sq: f64,
    // For a NUMERIC-typed STDDEV/VARIANCE (integer / NUMERIC input): the exact running Σx² as a
    // decimal, paired with the exact Σx in `dec_sum`. `None` until the first value is folded (or on
    // overflow past the 38-digit mantissa). A FLOAT-typed statistic never populates this and reads
    // the `f64` moments above instead.
    dec_sum_sq: Option<crate::numeric::Decimal>,
    // For BOOL_AND/BOOL_OR: the running boolean fold; `None` until the first non-NULL bool is seen.
    bool_fold: Option<bool>,
    // For BIT_AND/BIT_OR: the running integer bit fold; `None` until the first non-NULL int.
    bit_fold: Option<i64>,
    // For the two-argument statistical aggregates CORR/COVAR_POP/COVAR_SAMP: the moments of
    // the second value (`x`) and the cross term. `sum`/`sum_sq` hold the first value (`y`)'s sum and
    // sum of squares, and `count` the number of non-NULL `(y, x)` pairs.
    sum_x: f64,
    sum_x2: f64,
    sum_xy: f64,
}

/// The bytes pushing one more element onto `items` adds to what it holds: nothing while it has
/// room, else the room it grows by (it doubles, from at least four).
fn push_growth<T>(items: &Vec<T>) -> usize {
    if items.len() < items.capacity() {
        return 0;
    }
    let grown = items.capacity().saturating_mul(2).max(4);
    (grown - items.capacity()).saturating_mul(std::mem::size_of::<T>())
}

/// What one collected value holds beyond its place in the vector that collects it.
fn collected_bytes(value: &ast::Value) -> usize {
    super::ops::value_bytes(value) - std::mem::size_of::<ast::Value>()
}

/// The bytes one collected value adds to the size of the value an aggregate makes: what it holds
/// (the bytes of a text or a byte string), and 8 for its place, a number's own size.
fn content_bytes(value: &ast::Value) -> usize {
    collected_bytes(value) + 8
}

/// [`content_bytes`] of each value of `row`.
fn row_content_bytes(row: &[ast::Value]) -> usize {
    row.iter().map(content_bytes).sum()
}

impl Acc {
    /// Count a value this aggregate collects: `size` bytes of the value it makes, `held` bytes more
    /// of memory (the value's own, and the room the vector collecting it grows by). What it collects
    /// is its result, one value, and cannot go to disk: once the value it makes would be larger than
    /// the size limit of one value the aggregate is refused with `54000`, and once the server share
    /// has no room for what it holds, with `53200`. The work memory and the statement share, which
    /// bound the stages that can spill, do not bound it.
    fn collect(&mut self, held: usize, size: usize) -> Result<(), Error> {
        let limit = super::eval::max_value_bytes();
        let collected = self.collected_size.saturating_add(size);
        if collected > limit {
            return Err(Error::Coded {
                message: format!(
                    "an aggregate would collect more than the maximum size of one value, {limit} \
                     bytes ({collected} bytes collected); aggregate fewer rows per group"
                ),
                sqlstate: "54000",
            });
        }
        // What it collects is held in blocks of its own, which count against the statement.
        super::eval::room_for_value(held)?;
        if !self.collected.admit(held) {
            let held = self.collected.held().saturating_add(held);
            return Err(Error::Core(nusadb_core::Error::OutOfMemory(format!(
                "the memory the running statements share is in use ({held} bytes collected by \
                 one aggregate); run the statement again later, or raise --mem-budget"
            ))));
        }
        self.collected_size = collected;
        Ok(())
    }

    /// An accumulator for a fold that meets its rows in reverse: among equal MIN/MAX values the
    /// last one met (the earliest row) wins, as the forward fold keeps the first one.
    pub(super) fn reversed() -> Self {
        Self {
            later_ties_win: true,
            ..Self::default()
        }
    }
}

impl Acc {
    /// Fold a kernel-computed integer partial sum into this `SUM(Int)` accumulator — the vectorized
    /// counterpart of [`fold_value`]'s `SUM` arm. `int_sum` is a `wrapping_add` (identical to the
    /// per-value fold, which is associative mod 2^128) and `any_seen` is set so a non-empty group is
    /// not finalized to `NULL`. `sum`/`count` are intentionally not touched: `finalize_aggregate`
    /// reads only `int_sum`/`any_seen` for an integer-typed `SUM`, so they are dead for this call.
    pub(crate) const fn fold_int_sum_partial(&mut self, partial: i128) {
        self.int_sum = self.int_sum.wrapping_add(partial);
        self.any_seen = true;
    }

    /// Add `n` to this `COUNT` accumulator (a per-group non-null / row count from the vectorized
    /// path). Matches [`fold_value`]'s `acc.count += 1` per counted row.
    pub(crate) const fn add_count(&mut self, n: i64) {
        self.count += n;
    }

    /// Fold a kernel-computed integer group minimum into this `MIN(Int)` accumulator — identical to
    /// [`fold_value`]'s `MIN` arm (`eval::compare` decides the keep, so cross-batch merge order is
    /// irrelevant for the total minimum).
    pub(crate) fn fold_min_int(&mut self, m: i64) {
        let v = ast::Value::Int(m);
        if self
            .min
            .as_ref()
            .is_none_or(|cur| eval::compare(&v, cur) == std::cmp::Ordering::Less)
        {
            self.min = Some(v);
        }
    }

    /// Fold a kernel-computed integer group maximum into this `MAX(Int)` accumulator — identical to
    /// [`fold_value`]'s `MAX` arm.
    pub(crate) fn fold_max_int(&mut self, m: i64) {
        let v = ast::Value::Int(m);
        if self
            .max
            .as_ref()
            .is_none_or(|cur| eval::compare(&v, cur) == std::cmp::Ordering::Greater)
        {
            self.max = Some(v);
        }
    }
}

/// Finalize one `REGR_*` linear-regression aggregate from the `(y, x)` pair moments. All but
/// `REGR_COUNT` are `NULL` for an empty group; the slope/intercept/R² are additionally `NULL` when
/// `Sxx` is `0` (a vertical fit), and `REGR_R2` is `1` when `Syy` is `0`.
#[allow(
    clippy::cast_precision_loss,
    reason = "the pair count -> f64 widening is intended for the fractional statistics"
)]
fn regr_finalize(func: ast::AggregateFunc, acc: &Acc) -> ast::Value {
    use ast::AggregateFunc as F;
    // REGR_COUNT is the pair count and is always defined (0 for an empty group).
    if func == F::RegrCount {
        return ast::Value::Int(acc.count);
    }
    if acc.count < 1 {
        return ast::Value::Null;
    }
    let n = acc.count as f64;
    let avgx = acc.sum_x / n;
    let avgy = acc.sum / n;
    // Σ(x−avgx)², Σ(y−avgy)², Σ(x−avgx)(y−avgy); the squared terms are clamped against float
    // cancellation, the cross term may legitimately be negative.
    let sxx = (acc.sum_x2 - acc.sum_x * acc.sum_x / n).max(0.0);
    let syy = (acc.sum_sq - acc.sum * acc.sum / n).max(0.0);
    let sxy = acc.sum_xy - acc.sum_x * acc.sum / n;
    match func {
        F::RegrAvgx => ast::Value::Float(avgx),
        F::RegrAvgy => ast::Value::Float(avgy),
        F::RegrSxx => ast::Value::Float(sxx),
        F::RegrSyy => ast::Value::Float(syy),
        F::RegrSxy => ast::Value::Float(sxy),
        F::RegrSlope if sxx != 0.0 => ast::Value::Float(sxy / sxx),
        F::RegrIntercept if sxx != 0.0 => {
            let slope = sxy / sxx;
            ast::Value::Float(slope.mul_add(-avgx, avgy))
        },
        F::RegrR2 if sxx != 0.0 => {
            if syy == 0.0 {
                ast::Value::Float(1.0)
            } else {
                ast::Value::Float(sxy.powi(2) / (sxx * syy))
            }
        },
        // RegrSlope/RegrIntercept/RegrR2 with Sxx == 0 (undefined fit), or any non-REGR function.
        _ => ast::Value::Null,
    }
}

/// Whether `ty` is one of the integer widths (`SMALLINT`/`INT`/`BIGINT`). Because an expression now
/// carries its integer width, a `BIGINT`/`SMALLINT` aggregate argument must take the
/// same exact-i128 path as a plain `INT` rather than falling through to float accumulation.
pub(crate) const fn is_integer(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::SmallInt | ColumnType::Int | ColumnType::BigInt
    )
}

/// The error for an INTERVAL aggregate whose total does not fit an interval (`22008`, like the
/// same overflow in `interval + interval`).
fn interval_overflow() -> Error {
    super::eval::interval_overflow()
}

/// The INTERVAL total an accumulator folded, or the overflow error if a field overflowed.
fn interval_total(acc: &Acc) -> Result<ast::Value, Error> {
    if acc.iv_overflow {
        return Err(interval_overflow());
    }
    Ok(ast::Value::Interval(acc.iv_sum))
}

/// Produce the final value of one aggregate from its accumulator.
#[allow(
    clippy::cast_precision_loss,
    reason = "final integer-sum / count -> f64 to form a fractional average"
)]
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-aggregate finalization; length tracks the aggregate set"
)]
pub(crate) fn finalize_aggregate(mut acc: Acc, call: &AggregateCall) -> Result<ast::Value, Error> {
    use crate::ast::AggregateFunc as F;
    if let Some(deferred) = acc.deferred.take() {
        fold_deferred(&mut acc, call, &deferred)?;
    }
    Ok(match call.func {
        F::Count => ast::Value::Int(acc.count),
        // GROUPING(...): the `0` placeholder ("nothing grouped away"). The grouping-sets path
        // overwrites this per super-aggregate row via `grouping_mask`; any other path (plain GROUP BY
        // never emits a GROUPING call) keeps `0`.
        F::Grouping => ast::Value::Int(0),
        F::Sum => {
            if !acc.any_seen {
                ast::Value::Null
            } else if call.result_ty == ColumnType::Interval {
                interval_total(&acc)?
            } else if matches!(call.result_ty, ColumnType::Numeric { .. }) {
                // A NUMERIC-typed SUM is exact. SUM(BIGINT) promotes to NUMERIC so a total past the
                // 64-bit range is the exact large number, not an overflow error; it reads the exact
                // i128 integer accumulator (like `AVG(int)`). SUM(NUMERIC) reads the exact decimal
                // accumulator.
                if call.arg.as_ref().is_some_and(|a| is_integer(a.ty)) {
                    ast::Value::Numeric(crate::numeric::Decimal::from_i128(acc.int_sum))
                } else {
                    ast::Value::Numeric(acc.dec_sum.ok_or_else(numeric_overflow)?)
                }
            } else if is_integer(call.result_ty) {
                // SUM over any integer width returns an integer from the exact i128 accumulator;
                // overflowing i64 is an error rather than a silent f64-truncated wrong answer.
                ast::Value::Int(i64::try_from(acc.int_sum).map_err(|_| numeric_overflow())?)
            } else {
                ast::Value::Float(acc.sum)
            }
        },
        F::Avg => {
            if acc.count == 0 {
                ast::Value::Null
            } else if call.result_ty == ColumnType::Interval {
                // The field-wise total divided by the count, with the `interval / number` carry.
                let ast::Value::Interval(total) = interval_total(&acc)? else {
                    return Ok(ast::Value::Null);
                };
                ast::Value::Interval(
                    total
                        .checked_div_f64(acc.count as f64)
                        .ok_or_else(interval_overflow)?,
                )
            } else if matches!(call.result_ty, ColumnType::Numeric { .. }) {
                // AVG over an exact type (Int / NUMERIC) is exact NUMERIC — `AVG(int)` divides the
                // exact i128 sum, never an f64-accumulated one, so it stays exact past 2^53 and
                // matches the NUMERIC division precision. The sum comes from the i128
                // accumulator for an integer argument or the Decimal accumulator for a NUMERIC one.
                let sum = if call.arg.as_ref().is_some_and(|a| is_integer(a.ty)) {
                    crate::numeric::Decimal::from_i128(acc.int_sum)
                } else {
                    acc.dec_sum.ok_or_else(numeric_overflow)?
                };
                let avg = sum
                    .checked_div(&crate::numeric::Decimal::from_i64(acc.count))
                    .ok_or_else(numeric_overflow)?;
                ast::Value::Numeric(avg)
            } else {
                // AVG(FLOAT) stays FLOAT.
                ast::Value::Float(acc.sum / acc.count as f64)
            }
        },
        F::Min => acc.min.unwrap_or(ast::Value::Null),
        F::Max => acc.max.unwrap_or(ast::Value::Null),
        F::PercentileCont | F::PercentileDisc | F::Mode => finalize_ordered_set(
            call.func,
            call.fraction,
            call.ordered_set_descending,
            acc.ordered_values,
        ),
        // Hypothetical-set aggregates: rank the constant direct-argument tuple against the collected
        // ordered set of key tuples, comparing lexicographically with each key's own direction and
        // NULL placement. The arguments are per-group constants (resolved against an empty scope),
        // so they evaluate without a row; a stray column reference errors loudly here rather than panics.
        F::Rank | F::DenseRank | F::PercentRank | F::CumeDist => {
            let mut arg_tuple = Vec::with_capacity(call.hypothetical_args.len());
            for arg in &call.hypothetical_args {
                arg_tuple.push(eval::eval(arg, &Row::new())?);
            }
            finalize_hypothetical_set(
                call.func,
                &arg_tuple,
                &call.ordered_set_keys,
                &acc.ordered_key_tuples,
            )
        },
        // ARRAY_AGG: the collected values as an array; an empty group (nothing seen) → NULL.
        // An `ORDER BY` clause reorders the values before they form the array.
        F::ArrayAgg => {
            if acc.any_seen {
                let items = if call.order_by.is_empty() {
                    acc.array_items
                } else {
                    sort_agg_values(acc.array_items, acc.agg_sort_keys, &call.order_by)
                };
                ast::Value::Array(items)
            } else {
                ast::Value::Null
            }
        },
        // JSONB_AGG: the collected values serialized into a JSON array (a NULL element becomes JSON
        // `null`); an empty group → NULL. `ORDER BY` reorders the elements before serialization.
        F::JsonbAgg => {
            if acc.any_seen {
                let items = if call.order_by.is_empty() {
                    acc.array_items
                } else {
                    sort_agg_values(acc.array_items, acc.agg_sort_keys, &call.order_by)
                };
                // Written one value at a time, each read into a tree only while it is written.
                ast::Value::Json(eval::json_array_text(&items)?)
            } else {
                ast::Value::Null
            }
        },
        // JSON_AGG: the collected values written as a `json` array, `[a, b]`, each as the `json`
        // builders write it; an array or row element starts on a new line, as the reference writes
        // one. An empty group → NULL.
        F::JsonAgg => {
            if acc.any_seen {
                let items = if call.order_by.is_empty() {
                    acc.array_items
                } else {
                    sort_agg_values(acc.array_items, acc.agg_sort_keys, &call.order_by)
                };
                let structured = call.arg.as_ref().is_some_and(json_agg_structured);
                let mut out = String::from("[");
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                        if structured && !matches!(item, ast::Value::Null) {
                            out.push_str("\n ");
                        }
                    }
                    eval::append_json_kept(item, &mut out)?;
                    eval::within_value_limit(out.len())?;
                }
                out.push(']');
                ast::Value::JsonText(out)
            } else {
                ast::Value::Null
            }
        },
        // JSON_OBJECT_AGG: the collected (key, value) pairs written as a `json` object,
        // `{ "k" : v, ... }`, in input order, a key given twice kept twice; an empty group → NULL.
        F::JsonObjectAgg => {
            if acc.any_seen {
                let mut out = String::from("{ ");
                for (i, (key, value)) in acc.object_keys.iter().zip(&acc.array_items).enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    crate::json::append_string(&crate::display::value_text(key), &mut out);
                    out.push_str(" : ");
                    eval::append_json_kept(value, &mut out)?;
                    eval::within_value_limit(out.len())?;
                }
                out.push_str(" }");
                ast::Value::JsonText(out)
            } else {
                ast::Value::Null
            }
        },
        // JSONB_OBJECT_AGG: the collected (key, value) pairs assembled into a JSON object. Keys render
        // to text; duplicate keys keep the last value (binary JSON dedups); an empty group → NULL.
        F::JsonbObjectAgg => {
            if acc.any_seen {
                let pairs = acc
                    .object_keys
                    .iter()
                    .zip(acc.array_items.iter())
                    .map(|(k, v)| (crate::display::value_text(k), v))
                    .collect();
                ast::Value::Json(eval::json_object_text(pairs)?)
            } else {
                ast::Value::Null
            }
        },
        // STRING_AGG: the collected text values joined by the separator; NULL for an empty group.
        // An `ORDER BY` clause reorders the values before they are joined.
        F::StringAgg if call.order_by.is_empty() => {
            acc.text.map_or(ast::Value::Null, ast::Value::Text)
        },
        F::StringAgg => {
            if acc.any_seen {
                let items = if call.order_by.is_empty() {
                    acc.array_items
                } else {
                    sort_agg_values(acc.array_items, acc.agg_sort_keys, &call.order_by)
                };
                let sep = call.separator.as_deref().unwrap_or("");
                let joined = items
                    .iter()
                    .map(|v| match v {
                        ast::Value::Text(s) => s.clone(),
                        other => crate::display::value_text(other),
                    })
                    .collect::<Vec<_>>()
                    .join(sep);
                ast::Value::Text(joined)
            } else {
                ast::Value::Null
            }
        },
        // BOOL_AND / BOOL_OR: the folded boolean, or NULL for an empty / all-NULL group.
        F::BoolAnd | F::BoolOr => acc.bool_fold.map_or(ast::Value::Null, ast::Value::Bool),
        // BIT_AND / BIT_OR / BIT_XOR: the folded integer, or NULL for an empty / all-NULL group.
        F::BitAnd | F::BitOr | F::BitXor => acc.bit_fold.map_or(ast::Value::Null, ast::Value::Int),
        // COVAR_POP / COVAR_SAMP / CORR over the (y, x) pairs. `sum`/`sum_sq` are Σy/Σy²,
        // `sum_x`/`sum_x2` are Σx/Σx², `sum_xy` is Σxy, `count` is the pair count `n`.
        F::CovarPop | F::CovarSamp => {
            let min = if call.func == F::CovarPop { 1 } else { 2 };
            if acc.count < min {
                ast::Value::Null
            } else {
                let n = acc.count as f64;
                let divisor = if call.func == F::CovarPop { n } else { n - 1.0 };
                ast::Value::Float((acc.sum_xy - acc.sum_x * acc.sum / n) / divisor)
            }
        },
        F::Corr => {
            if acc.count < 1 {
                ast::Value::Null
            } else {
                let n = acc.count as f64;
                let cov = n.mul_add(acc.sum_xy, -(acc.sum_x * acc.sum));
                let var_x = n.mul_add(acc.sum_x2, -(acc.sum_x * acc.sum_x)).max(0.0);
                let var_y = n.mul_add(acc.sum_sq, -(acc.sum * acc.sum)).max(0.0);
                let denom = (var_x * var_y).sqrt();
                // Either input having zero variance leaves the correlation undefined (NULL).
                if denom == 0.0 {
                    ast::Value::Null
                } else {
                    ast::Value::Float(cov / denom)
                }
            }
        },
        // The REGR_* linear-regression family over the (y, x) pairs; each is a closed-form
        // function of the same moment sums.
        F::RegrCount
        | F::RegrAvgx
        | F::RegrAvgy
        | F::RegrSxx
        | F::RegrSyy
        | F::RegrSxy
        | F::RegrSlope
        | F::RegrIntercept
        | F::RegrR2 => regr_finalize(call.func, &acc),
        // STDDEV / VARIANCE: the sample statistic; NULL for fewer than two values. Integer / NUMERIC
        // input yields an exact NUMERIC statistic; FLOAT input the f64 statistic (a tiny negative
        // variance from float cancellation is clamped to 0).
        F::Stddev | F::Variance => {
            if acc.count < 2 {
                ast::Value::Null
            } else if matches!(call.result_ty, ColumnType::Numeric { .. }) {
                numeric_variance(&acc, true, call.func == F::Stddev)?
            } else {
                let n = acc.count as f64;
                let variance = ((acc.sum_sq - acc.sum * acc.sum / n) / (n - 1.0)).max(0.0);
                ast::Value::Float(if call.func == F::Variance {
                    variance
                } else {
                    variance.sqrt()
                })
            }
        },
        // STDDEV_POP / VAR_POP: the population statistic (divisor `n`); NULL only for an empty group.
        F::StddevPop | F::VarPop => {
            if acc.count < 1 {
                ast::Value::Null
            } else if matches!(call.result_ty, ColumnType::Numeric { .. }) {
                numeric_variance(&acc, false, call.func == F::StddevPop)?
            } else {
                let n = acc.count as f64;
                let variance = ((acc.sum_sq - acc.sum * acc.sum / n) / n).max(0.0);
                ast::Value::Float(if call.func == F::VarPop {
                    variance
                } else {
                    variance.sqrt()
                })
            }
        },
    })
}

/// The exact NUMERIC sample/population variance (or, when `sqrt`, its square root) from the decimal
/// moment sums `Σx` (`dec_sum`) and `Σx²` (`dec_sum_sq`), matching the reference engine's value and
/// result scale. The numerator `N·Σx² − (Σx)²` and denominator (`N·(N−1)` sample, `N²` population)
/// are exact; the final division carries the reference engine's ≥16-significant-digit scale, and the
/// standard deviation takes the square root at the variance's own scale. A constant group has a zero
/// numerator, reported as `0` (scale 0) — exactly as the reference engine does.
fn numeric_variance(acc: &Acc, sample: bool, sqrt: bool) -> Result<ast::Value, Error> {
    use crate::numeric::Decimal;
    let sum = acc.dec_sum.ok_or_else(numeric_overflow)?;
    let sum_sq = acc.dec_sum_sq.ok_or_else(numeric_overflow)?;
    let n = i128::from(acc.count);
    // numerator = N·Σx² − (Σx)²
    let numerator = Decimal::from_i128(n)
        .checked_mul(&sum_sq)
        .and_then(|n_sxx| {
            sum.checked_mul(&sum)
                .and_then(|sx2| n_sxx.checked_sub(&sx2))
        })
        .ok_or_else(numeric_overflow)?;
    // Exact arithmetic keeps the numerator ≥ 0; a zero (constant group) is variance/stddev 0 at
    // scale 0, matching the reference engine.
    if numerator.mantissa <= 0 {
        return Ok(ast::Value::Numeric(Decimal::ZERO));
    }
    let divisor = if sample { n * (n - 1) } else { n * n };
    let variance = numerator
        .checked_div(&Decimal::from_i128(divisor))
        .ok_or_else(numeric_overflow)?;
    if sqrt {
        let root = variance
            .sqrt_round(variance.scale)
            .ok_or_else(numeric_overflow)?;
        Ok(ast::Value::Numeric(root))
    } else {
        Ok(ast::Value::Numeric(variance))
    }
}

/// Compute an ordered-set aggregate (`PERCENTILE_CONT`/`PERCENTILE_DISC`, `MODE`) over the
/// group's collected ordering values. An empty group yields `NULL`.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "percentile rank math is f64; the group size and ranks are small non-negative counts"
)]
fn finalize_ordered_set(
    func: ast::AggregateFunc,
    fraction: Option<f64>,
    descending: bool,
    mut values: Vec<ast::Value>,
) -> ast::Value {
    use crate::ast::AggregateFunc as F;
    if values.is_empty() {
        return ast::Value::Null;
    }
    values.sort_by(eval::compare);
    // A `DESC` WITHIN GROUP ordering reverses the set; the percentile/mode formulas below then apply
    // the fraction from the top (e.g. `percentile_cont(0.25) ... DESC` = the value 25% from the top).
    if descending {
        values.reverse();
    }
    let n = values.len();
    match func {
        // Continuous percentile: linear interpolation between the two values bracketing the rank
        // `f·(n−1)` (0-based). Numeric input only (guaranteed by the analyzer) → FLOAT.
        F::PercentileCont => {
            let f = fraction.unwrap_or(0.0);
            let rank = f * (n - 1) as f64;
            let lo = rank.floor() as usize;
            let hi = rank.ceil() as usize;
            let weight = rank - lo as f64;
            let lo_v = values.get(lo).map_or(0.0, value_as_f64);
            let hi_v = values.get(hi).map_or(0.0, value_as_f64);
            ast::Value::Float((hi_v - lo_v).mul_add(weight, lo_v))
        },
        // Discrete percentile: the first value whose 1-based position reaches `f·n`.
        F::PercentileDisc => {
            let f = fraction.unwrap_or(0.0);
            // `ceil(f·n)` clamped to `[1, n]`; for f=0 this is the first value.
            let pos = (f * n as f64).ceil() as usize;
            let idx = pos.clamp(1, n) - 1;
            values.get(idx).cloned().unwrap_or(ast::Value::Null)
        },
        // Mode: the most frequent value; ties resolve to the one that sorts first (smallest). Equal
        // values are adjacent after sorting, so a single run-length pass suffices.
        F::Mode => {
            let (mut best_start, mut best_len) = (0usize, 0usize);
            let mut i = 0;
            while i < n {
                let mut j = i + 1;
                while j < n
                    && values
                        .get(i)
                        .zip(values.get(j))
                        .is_some_and(|(a, b)| eval::compare(a, b) == std::cmp::Ordering::Equal)
                {
                    j += 1;
                }
                if j - i > best_len {
                    best_len = j - i;
                    best_start = i;
                }
                i = j;
            }
            values.get(best_start).cloned().unwrap_or(ast::Value::Null)
        },
        _ => ast::Value::Null,
    }
}

/// Order one key column of a collected tuple's value `row` against the hypothetical `arg` value,
/// honoring the key's direction and `NULLS FIRST/LAST` placement. `Less` = `row` sorts before `arg`
/// at this column, `Greater` = after, `Equal` = a tie (compare the next column). A `NULL`'s position
/// is fixed by `nulls_first` **independent of `descending`**: `NULLS FIRST` puts it at the front,
/// `NULLS LAST` at the back. `descending` only flips the order of two non-`NULL` values.
fn ordered_set_element_cmp(
    row: &ast::Value,
    arg: &ast::Value,
    key: &OrderedSetKey,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (row, arg) {
        // Two NULLs tie at this column.
        (ast::Value::Null, ast::Value::Null) => Ordering::Equal,
        // The row's NULL sits at the front (NULLS FIRST → before arg) or back (NULLS LAST → after).
        (ast::Value::Null, _) => {
            if key.nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        },
        // The arg's NULL sits at the front (NULLS FIRST → arg before row) or back (arg after row).
        (_, ast::Value::Null) => {
            if key.nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        },
        // Both non-NULL: the direction-aware value compare.
        (r, a) => match eval::compare(r, a) {
            Ordering::Less if key.descending => Ordering::Greater,
            Ordering::Greater if key.descending => Ordering::Less,
            ord => ord,
        },
    }
}

/// Lexicographic order of a collected key tuple `row` against a comparison tuple `other` under the
/// per-key direction + NULL placement in `keys`: the first column that is not a tie decides; an
/// all-tie tuple returns `Equal`. `other` is either the hypothetical `arg` (for the rank counts) or
/// another collected tuple (for the `DENSE_RANK` distinct grouping — equality is arg-independent).
/// The three slices are the same length by construction (one entry per `ORDER BY` key).
fn ordered_set_tuple_cmp(
    row: &[ast::Value],
    other: &[ast::Value],
    keys: &[OrderedSetKey],
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    for ((r, a), key) in row.iter().zip(other).zip(keys) {
        match ordered_set_element_cmp(r, a, key) {
            Ordering::Equal => {},
            other => return other,
        }
    }
    Ordering::Equal
}

/// Compute a hypothetical-set aggregate (`RANK` / `DENSE_RANK` / `PERCENT_RANK` / `CUME_DIST` in
/// their `WITHIN GROUP (ORDER BY k1, …, kN)` form) — report where the constant hypothetical tuple
/// `arg` would rank if inserted into the group's collected key `tuples`. Each column is compared
/// under its own `keys[i]` direction and `NULLS FIRST/LAST` placement; comparison is lexicographic
/// and every row (NULL keys included) is in the set and in `n`.
///
/// Let `n = tuples.len()`, `t ≺ arg` = [`ordered_set_tuple_cmp`] returns `Less`, `t ≼ arg` = `Less`
/// or `Equal`:
///
/// - `RANK` = `1 + count(t ≺ arg)` (rank with gaps) — `BIGINT`.
/// - `DENSE_RANK` = `1 + count(distinct t ≺ arg)` (rank without gaps) — `BIGINT`.
/// - `PERCENT_RANK` = `(rank − 1) / n`, i.e. `count(t ≺ arg) / n`, and `0` when `n = 0` — `FLOAT`.
/// - `CUME_DIST` = `(count(t ≼ arg) + 1) / (n + 1)` — `FLOAT`.
///
/// An empty group is not special-cased: `n = 0` yields `RANK`/`DENSE_RANK` `1`, `PERCENT_RANK` `0`,
/// and `CUME_DIST` `1` — matching the reference oracle.
#[allow(
    clippy::cast_precision_loss,
    reason = "the group size and rank counts are small non-negative counts widened to f64 ratios"
)]
fn finalize_hypothetical_set(
    func: ast::AggregateFunc,
    arg: &[ast::Value],
    keys: &[OrderedSetKey],
    tuples: &[Vec<ast::Value>],
) -> ast::Value {
    use std::cmp::Ordering;

    use crate::ast::AggregateFunc as F;
    let precedes = |t: &Vec<ast::Value>| ordered_set_tuple_cmp(t, arg, keys) == Ordering::Less;
    let precedes_or_ties =
        |t: &Vec<ast::Value>| ordered_set_tuple_cmp(t, arg, keys) != Ordering::Greater;
    let n = tuples.len();
    match func {
        // RANK: 1 + how many tuples sort strictly before the hypothetical one.
        F::Rank => {
            let before = tuples.iter().filter(|t| precedes(t)).count();
            ast::Value::Int(i64::try_from(before).unwrap_or(i64::MAX).saturating_add(1))
        },
        // DENSE_RANK: 1 + how many *distinct* tuples sort strictly before it. Sorting (by the same
        // direction-aware order, arg-independent for equality) makes equal tuples adjacent so a
        // dedup collapses each run to one; a NULL ties only another NULL in the same column.
        F::DenseRank => {
            let mut distinct: Vec<Vec<ast::Value>> =
                tuples.iter().filter(|t| precedes(t)).cloned().collect();
            distinct.sort_by(|a, b| ordered_set_tuple_cmp(a, b, keys));
            distinct.dedup_by(|a, b| ordered_set_tuple_cmp(a, b, keys) == Ordering::Equal);
            ast::Value::Int(
                i64::try_from(distinct.len())
                    .unwrap_or(i64::MAX)
                    .saturating_add(1),
            )
        },
        // PERCENT_RANK: (rank − 1) / n = count(strictly before) / n; 0 for an empty group.
        F::PercentRank => {
            let before = tuples.iter().filter(|t| precedes(t)).count();
            let pr = if n == 0 {
                0.0
            } else {
                before as f64 / n as f64
            };
            ast::Value::Float(pr)
        },
        // CUME_DIST: (count(≼ arg) + 1) / (n + 1).
        F::CumeDist => {
            let le = tuples.iter().filter(|t| precedes_or_ties(t)).count();
            ast::Value::Float((le as f64 + 1.0) / (n as f64 + 1.0))
        },
        _ => ast::Value::Null,
    }
}

/// Record the `ORDER BY` sort-key tuple for the value just collected into `acc.array_items`, keeping
/// the two vectors parallel. A no-op when the call has no `ORDER BY`.
fn push_agg_sort_keys(acc: &mut Acc, call: &AggregateCall, row: &Row) -> Result<(), Error> {
    if call.order_by.is_empty() {
        return Ok(());
    }
    let mut keys = Vec::with_capacity(call.order_by.len());
    for key in &call.order_by {
        keys.push(eval_arg(&key.expr, row)?);
    }
    // The keys an ordered aggregate sorts its values by are held beside them.
    acc.collect(
        super::ops::row_bytes(&keys) - std::mem::size_of::<Row>() + push_growth(&acc.agg_sort_keys),
        row_content_bytes(&keys),
    )?;
    acc.agg_sort_keys.push(keys);
    Ok(())
}

/// Reorder the collected `ARRAY_AGG` / `STRING_AGG` values by their recorded `ORDER BY` keys.
/// `keys` is parallel to `items`; the sort is stable, so equal keys keep input order.
fn sort_agg_values(
    items: Vec<ast::Value>,
    keys: Vec<Vec<ast::Value>>,
    order_by: &[OrderByKey],
) -> Vec<ast::Value> {
    let mut paired: Vec<(Vec<ast::Value>, ast::Value)> = keys.into_iter().zip(items).collect();
    paired.sort_by(|(ka, _), (kb, _)| {
        // The key tuples and `order_by` are the same length (one key per ORDER BY item), so zipping
        // all three keeps the comparison in lock-step without indexing.
        for ((a, b), key) in ka.iter().zip(kb).zip(order_by) {
            let ord = eval::compare_order_key(a, b, key.ascending, key.nulls);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
    paired.into_iter().map(|(_, value)| value).collect()
}

/// Fold a set of rows into one aggregate result row. Takes any single-pass iterator of `&Row` so
/// callers (group-by buckets, grouping sets, window frames) can fold over **borrowed** rows —
/// indices into the input or a sub-slice — without cloning them into a fresh `Vec`.
pub(crate) fn fold_aggregates<'a, I>(calls: &[AggregateCall], input_rows: I) -> Result<Row, Error>
where
    I: IntoIterator<Item = &'a Row>,
{
    let mut accs = vec![Acc::default(); calls.len()];
    for row in input_rows {
        accumulate_row(&mut accs, calls, row)?;
    }
    let mut out = Vec::with_capacity(calls.len());
    for (acc, call) in accs.into_iter().zip(calls) {
        out.push(finalize_aggregate(acc, call)?);
    }
    Ok(out)
}

/// Whether `call` is a plain `COUNT(*)` — the count-every-row aggregate with no argument, no
/// `DISTINCT`, and no `FILTER`. Such a call needs only the row count, not any row's contents.
///
/// A row-value `COUNT` also carries no `arg`, so it is excluded explicitly: counting input rows
/// would be a wrong answer the moment its fields are folded (`DISTINCT`), and a right one only by
/// accident otherwise.
const fn is_plain_count_star(call: &AggregateCall) -> bool {
    matches!(call.func, ast::AggregateFunc::Count)
        && call.arg.is_none()
        && call.row_args.is_empty()
        && !call.distinct
        && call.filter.is_none()
}

/// `COUNT(*)` fast-path: when a scalar aggregate is one or more plain `COUNT(*)`s directly over a
/// base-table `SeqScan`, the answer is just the number of visible rows — [`count_table`] counts them
/// without decoding any row, instead of the fold materializing every row's full width only to
/// discard it. Returns the single output row, or `None` when the shape does not qualify (a `FILTER`,
/// `DISTINCT`, an argument, an intervening `Filter`/projection, or any non-`COUNT(*)` call) so the
/// caller folds the streamed input as usual. Byte-identical to the fold: each `COUNT(*)` slot is
/// `Int(count)` (see [`finalize_aggregate`]).
pub(super) fn scalar_count_star_fast(
    input: &PhysicalOperator,
    calls: &[AggregateCall],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<Row>, Error> {
    let PhysicalOperator::SeqScan { table, .. } = input else {
        return Ok(None);
    };
    if calls.is_empty() || !calls.iter().all(is_plain_count_star) {
        return Ok(None);
    }
    let n = super::scan::count_table(table, engine, txn)?;
    // EXPLAIN ANALYZE per-node actuals: the fast-path never streams the scan through its counting
    // source, so record the scan node's row count here (the aggregate's own one row is recorded by
    // the caller's node wrapper). Keyed by the scan node's address in the executed plan tree.
    if super::instrument::enabled() {
        super::instrument::record(super::instrument::key(input), n as u64);
    }
    let count = i64::try_from(n).map_err(|_| numeric_overflow())?;
    Ok(Some(vec![ast::Value::Int(count); calls.len()]))
}

/// Fold a **pulled row stream** into one scalar-aggregate output row without materializing the
/// input: `count`/`sum`/`min`/`max`/`avg` hold O(1) accumulator state
/// (DISTINCT / ordered-set / `array_agg` hold what they inherently must), where the materializing
/// path held the entire scan and ran out of memory on a full-table `count(*)` past ~1M rows.
/// Yields exactly what
/// [`fold_aggregates`] over the same rows would.
///
/// # Errors
/// Propagates streaming and aggregate-evaluation errors.
pub(super) fn fold_aggregates_streamed(
    calls: &[AggregateCall],
    source: &mut dyn super::stream::RowSource,
) -> Result<Row, Error> {
    let mut accs = vec![Acc::default(); calls.len()];
    while let Some(row) = source.try_next()? {
        accumulate_row(&mut accs, calls, &row)?;
    }
    let mut out = Vec::with_capacity(calls.len());
    for (acc, call) in accs.into_iter().zip(calls) {
        out.push(finalize_aggregate(acc, call)?);
    }
    Ok(out)
}

/// The aggregate functions whose value over a sliding frame is maintainable in O(1) per frame-edge
/// move — reproducing [`finalize_aggregate`] over the frame EXACTLY. See [`sliding_window_aggregate`].
#[derive(Clone, Copy)]
enum SlideKind {
    CountStar, // count(*): the frame width (NULLs included)
    CountExpr, // count(expr): non-NULL values
    SumInt,    // SUM over an integer result: exact i128 add/subtract
    SumDec,    // SUM over a NUMERIC result: exact Decimal add/subtract
    Avg,       // AVG over an exact (integer/NUMERIC) result: exact sum / count
    Min,       // MIN via a monotonic (increasing) deque
    Max,       // MAX via a monotonic (decreasing) deque
}

/// The state of an aggregate over a sliding frame: rows enter at the high edge and leave at the low
/// edge, both only moving forward, and [`SlideState::value`] reproduces [`finalize_aggregate`] over
/// the rows inside exactly.
pub(super) struct SlideState {
    kind: SlideKind,
    /// Non-NULL value count (SUM/AVG `any_seen` + AVG divisor + count(expr)).
    count: i64,
    int_sum: i128,
    dec_sum: crate::numeric::Decimal,
    /// Monotonic deque of (pos, value) for MIN/MAX. Positions increase front-to-back, so a position
    /// leaving the frame is only ever the front.
    deque: std::collections::VecDeque<(usize, ast::Value)>,
    deque_bytes: usize,
}

impl SlideState {
    /// The state for `call`, or `None` when it has no exact sliding form: a `FILTER` (the slide never
    /// sees the predicate), a row-value COUNT, or a SUM/AVG over a FLOAT result (a running total
    /// would drift under add/subtract and diverge from the from-scratch fold).
    pub(super) const fn new(call: &AggregateCall) -> Option<Self> {
        use crate::ast::AggregateFunc as F;
        if call.filter.is_some() {
            return None;
        }
        let kind = match call.func {
            F::Count if !call.row_args.is_empty() => return None,
            F::Count if call.arg.is_none() => SlideKind::CountStar,
            F::Count => SlideKind::CountExpr,
            F::Min => SlideKind::Min,
            F::Max => SlideKind::Max,
            F::Sum if is_integer(call.result_ty) => SlideKind::SumInt,
            F::Sum if matches!(call.result_ty, ColumnType::Numeric { .. }) => SlideKind::SumDec,
            F::Avg if matches!(call.result_ty, ColumnType::Numeric { .. }) => SlideKind::Avg,
            _ => return None,
        };
        Some(Self {
            kind,
            count: 0,
            int_sum: 0,
            dec_sum: crate::numeric::Decimal::ZERO,
            deque: std::collections::VecDeque::new(),
            deque_bytes: 0,
        })
    }

    /// Whether leaving rows need their value (MIN/MAX and COUNT(*) do not).
    pub(super) const fn reads_leaving(&self) -> bool {
        matches!(
            self.kind,
            SlideKind::CountExpr | SlideKind::SumInt | SlideKind::SumDec | SlideKind::Avg
        )
    }

    /// Bytes the MIN/MAX deque holds (the only state that grows with the frame).
    pub(super) const fn held_bytes(&self) -> usize {
        self.deque_bytes
    }

    /// The row at `pos`, whose argument value is `value`, enters the frame.
    pub(super) fn add(&mut self, pos: usize, value: ast::Value) -> Result<(), Error> {
        let is_null = matches!(value, ast::Value::Null);
        match self.kind {
            SlideKind::CountStar => {},
            SlideKind::CountExpr => {
                if !is_null {
                    self.count += 1;
                }
            },
            SlideKind::SumInt => {
                if let ast::Value::Int(i) = value {
                    self.int_sum = self.int_sum.wrapping_add(i128::from(i));
                    self.count += 1;
                }
            },
            SlideKind::SumDec | SlideKind::Avg => {
                if let Some(d) = value_as_decimal(&value) {
                    self.dec_sum = self.dec_sum.checked_add(&d).ok_or_else(numeric_overflow)?;
                    self.int_sum = self.int_sum.wrapping_add(match value {
                        ast::Value::Int(i) => i128::from(i),
                        _ => 0,
                    });
                    self.count += 1;
                }
            },
            SlideKind::Min | SlideKind::Max => {
                if !is_null {
                    let drop = if matches!(self.kind, SlideKind::Min) {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Less
                    };
                    while self
                        .deque
                        .back()
                        .is_some_and(|(_, v)| eval::compare(v, &value) == drop)
                    {
                        if let Some((_, gone)) = self.deque.pop_back() {
                            self.deque_bytes = self
                                .deque_bytes
                                .saturating_sub(super::ops::value_row_bytes(&gone));
                        }
                    }
                    self.deque_bytes += super::ops::value_row_bytes(&value);
                    self.deque.push_back((pos, value));
                }
            },
        }
        Ok(())
    }

    /// The row at `pos` leaves the frame; `value` gives its argument value when
    /// [`reads_leaving`](Self::reads_leaving) says it is needed.
    pub(super) fn remove(
        &mut self,
        pos: usize,
        value: impl FnOnce() -> Result<ast::Value, Error>,
    ) -> Result<(), Error> {
        match self.kind {
            SlideKind::CountStar => {},
            SlideKind::CountExpr => {
                if !matches!(value()?, ast::Value::Null) {
                    self.count -= 1;
                }
            },
            SlideKind::SumInt => {
                if let ast::Value::Int(i) = value()? {
                    self.int_sum = self.int_sum.wrapping_sub(i128::from(i));
                    self.count -= 1;
                }
            },
            SlideKind::SumDec | SlideKind::Avg => {
                let value = value()?;
                if let Some(d) = value_as_decimal(&value) {
                    self.dec_sum = self.dec_sum.checked_sub(&d).ok_or_else(numeric_overflow)?;
                    self.int_sum = self.int_sum.wrapping_sub(match value {
                        ast::Value::Int(i) => i128::from(i),
                        _ => 0,
                    });
                    self.count -= 1;
                }
            },
            SlideKind::Min | SlideKind::Max => {
                if self.deque.front().is_some_and(|(at, _)| *at == pos)
                    && let Some((_, gone)) = self.deque.pop_front()
                {
                    self.deque_bytes = self
                        .deque_bytes
                        .saturating_sub(super::ops::value_row_bytes(&gone));
                }
            },
        }
        Ok(())
    }

    /// The aggregate over the `width` rows currently in the frame.
    pub(super) fn value(&self, width: usize, call: &AggregateCall) -> Result<ast::Value, Error> {
        if matches!(self.kind, SlideKind::CountStar) {
            return Ok(ast::Value::Int(i64::try_from(width).unwrap_or(i64::MAX)));
        }
        let front = self.deque.front().map(|(_, v)| v.clone());
        let (min, max) = match self.kind {
            SlideKind::Min => (front, None),
            SlideKind::Max => (None, front),
            _ => (None, None),
        };
        let acc = Acc {
            count: self.count,
            any_seen: self.count > 0,
            int_sum: self.int_sum,
            dec_sum: Some(self.dec_sum),
            min,
            max,
            ..Acc::default()
        };
        finalize_aggregate(acc, call)
    }
}

/// Evaluate an explicit-frame window aggregate in O(n) total with a sliding accumulator, when `call`
/// is one whose add/remove (or monotonic-deque) form reproduces [`finalize_aggregate`] over the
/// frame EXACTLY (see [`SlideState`]). Returns `Ok(false)` for any other aggregate, so the caller
/// folds each frame from scratch. This is the Leis'15 removable-aggregate optimisation for `ROWS`
/// frames: the previous per-row re-fold was O(n·w) in the frame width `w`, which a swinging `ROWS
/// BETWEEN x PRECEDING AND y FOLLOWING` (or `MIN`/`MAX`) drove toward O(n²) as `w` grew.
///
/// `frame_at(k)` is the inclusive `[lo, hi]` frame for row `k`, or `None` when the frame is empty.
/// The frames MUST be monotonic — both edges non-decreasing in `k`, and any empty frames confined to
/// the ends — which holds for `ROWS` frames (the caller restricts to those). `value_at(pos)`
/// evaluates the aggregate argument at ordered position `pos`; `emit(k, value)` receives each result.
///
/// # Errors
/// Propagates argument-evaluation and numeric-overflow errors.
pub(super) fn sliding_window_aggregate(
    call: &AggregateCall,
    n: usize,
    frame_at: impl Fn(usize) -> Option<(usize, usize)>,
    value_at: impl Fn(usize) -> Result<ast::Value, Error>,
    mut emit: impl FnMut(usize, ast::Value) -> Result<(), Error>,
) -> Result<bool, Error> {
    let Some(mut state) = SlideState::new(call) else {
        return Ok(false);
    };
    let mut cur_lo = 0usize; // live frame is the half-open [cur_lo, cur_hi)
    let mut cur_hi = 0usize;
    for k in 0..n {
        let Some((lo, hi)) = frame_at(k) else {
            // Empty frame (only ever at the ends for a ROWS frame): the empty-aggregate value.
            emit(k, finalize_aggregate(Acc::default(), call)?)?;
            continue;
        };
        // Advance the high edge: add each row entering the frame.
        while cur_hi <= hi {
            state.add(cur_hi, value_at(cur_hi)?)?;
            cur_hi += 1;
        }
        // Advance the low edge: remove each row leaving the frame.
        while cur_lo < lo {
            state.remove(cur_lo, || value_at(cur_lo))?;
            cur_lo += 1;
        }
        emit(k, state.value(cur_hi - cur_lo, call)?)?;
    }
    Ok(true)
}

/// Hash a group-key tuple compatibly with [`group_keys_equal`]: keys that compare
/// equal must land in the same bucket, so the equality probe stays authoritative (a collision
/// costs one comparison, never correctness). Each element delegates to [`distinct_hash`], which
/// was built for exactly this invariant and already handles the traps a naive `f64`-bits hash
/// reintroduces: `-0.0`/`+0.0` normalize together, every NaN shares one bucket (this codebase's
/// float compare treats all NaN as equal), and `Int`/`Numeric` hash the **exact** trimmed decimal
/// — two equal high-precision values whose `mantissa as f64` rounds differently across scales
/// still land together.
///
/// Scope note (same contract `DISTINCT` relies on): a `Float` never buckets with `Int`/`Numeric`.
/// That pair cannot reach a group key — a single key expression yields type-homogeneous values
/// (mixed numeric CASE/COALESCE branches are widened by the analyzer and **coerced at eval time**
/// via `coerce_numeric_to`), so cross-family equality only exists for value pairs no evaluated
/// key repertoire contains.
/// A fixed-seed [`ahash::AHasher`] for the hot bucketing hashes (`GROUP BY` keys, `DISTINCT`
/// aggregate values). ahash is ~3-5× faster than the standard `DefaultHasher` (SipHash-1-3) for the
/// short keys these paths hash per row, the residual cost measured on `GROUP BY`.
///
/// Fixed seeds keep it **deterministic**, which the bucketing invariant requires: two values that
/// [`eval::compare`] calls equal canonicalize to the same bytes here and so must hash to the same
/// value (`distinct_hash_agrees_with_compare_equality` pins this). The hash only ever *buckets* —
/// membership is always decided by `eval::compare` / [`group_keys_equal`] within the bucket (a
/// collision costs one comparison, never a wrong answer) — so swapping the non-cryptographic hash
/// function cannot change any result. (Not a hash-flooding regression either: the `DefaultHasher` it
/// replaces is likewise fixed-seed, and the outer `HashMap` index still re-hashes with its own
/// randomized state.)
fn fast_hasher() -> ahash::AHasher {
    use std::hash::BuildHasher as _;
    ahash::RandomState::with_seeds(
        0x9e37_79b9_7f4a_7c15,
        0xc2b2_ae3d_27d4_eb4f,
        0x1656_67b1_9e37_79f9,
        0x2545_f491_4f6c_dd1d,
    )
    .build_hasher()
}

pub(super) fn group_key_hash(key: &[ast::Value]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = fast_hasher();
    for value in key {
        distinct_hash(value).hash(&mut hasher);
    }
    hasher.finish()
}

/// Whether `json_agg` starts each element of `arg` on a new line, as the reference does for an
/// array element.
const fn json_agg_structured(arg: &TypedExpr) -> bool {
    matches!(arg.ty, ColumnType::Array(_))
}

/// Evaluate an aggregate argument / group key, fast-pathing the ubiquitous plain column reference
/// (`sum(col)`, `GROUP BY col`) past the expression interpreter. Mirrors
/// [`eval::eval`]'s `Column` arm exactly, including the malformed-tuple error.
fn eval_arg(expr: &TypedExpr, row: &Row) -> Result<ast::Value, Error> {
    if let crate::planner::TypedExprKind::Column(index) = expr.kind {
        return row
            .get(index)
            .cloned()
            .ok_or(Error::MalformedTuple { offset: index });
    }
    eval::eval(expr, row)
}

/// First-seen-ordered group states with a hash index over the keys: find-or-create
/// is O(1) amortized instead of a linear scan per row (O(rows × groups)). Emission order stays
/// the `states` insertion order. Shared with the vectorized `GroupedAggregate` so
/// both group-by paths probe **one** hash/equality contract instead of two that could drift.
pub(crate) struct GroupIndex {
    states: Vec<(Vec<ast::Value>, Vec<Acc>)>,
    index: HashMap<u64, Vec<usize>>,
}

impl GroupIndex {
    pub(crate) fn new() -> Self {
        Self {
            states: Vec::new(),
            index: HashMap::new(),
        }
    }

    /// The position of `key`'s group, creating it (with `calls_len` fresh accumulators) on first
    /// sight. `key` is consumed only when the group is new.
    pub(crate) fn find_or_create(&mut self, key: Vec<ast::Value>, calls_len: usize) -> usize {
        let bucket = self.index.entry(group_key_hash(&key)).or_default();
        let found = bucket.iter().copied().find(|&at| {
            self.states
                .get(at)
                .is_some_and(|(k, _)| group_keys_equal(k, &key))
        });
        found.unwrap_or_else(|| {
            let at = self.states.len();
            self.states.push((key, vec![Acc::default(); calls_len]));
            bucket.push(at);
            at
        })
    }

    /// The position of `key`'s group, making it (with `calls_len` fresh accumulators) on first sight
    /// when `admit` lets it in: `Err(key)` when it does not.
    pub(crate) fn find_or_admit(
        &mut self,
        key: Vec<ast::Value>,
        calls_len: usize,
        admit: impl FnOnce(&Vec<ast::Value>) -> bool,
    ) -> Result<usize, Vec<ast::Value>> {
        let bucket = self.index.entry(group_key_hash(&key)).or_default();
        let found = bucket.iter().copied().find(|&at| {
            self.states
                .get(at)
                .is_some_and(|(k, _)| group_keys_equal(k, &key))
        });
        match found {
            Some(at) => Ok(at),
            None if admit(&key) => {
                let at = self.states.len();
                self.states.push((key, vec![Acc::default(); calls_len]));
                bucket.push(at);
                Ok(at)
            },
            None => Err(key),
        }
    }

    /// The position of `key`'s group, if there is one.
    pub(crate) fn find(&self, key: &[ast::Value]) -> Option<usize> {
        self.index
            .get(&group_key_hash(key))?
            .iter()
            .copied()
            .find(|&at| {
                self.states
                    .get(at)
                    .is_some_and(|(k, _)| group_keys_equal(k, key))
            })
    }

    pub(crate) fn accs_at(&mut self, at: usize) -> Option<&mut Vec<Acc>> {
        self.states.get_mut(at).map(|(_, accs)| accs)
    }

    /// The number of distinct groups seen so far (group ids are dense in `0..len`).
    pub(crate) const fn len(&self) -> usize {
        self.states.len()
    }

    /// Consume the index into its `(key, accumulators)` states, in first-seen order.
    pub(crate) fn into_states(self) -> Vec<(Vec<ast::Value>, Vec<Acc>)> {
        self.states
    }
}

/// Whether values of `ty` are safe under parallel partial aggregation's merge: two values
/// that [`eval::compare`] calls equal must be **byte-identical**, because a first-seen tie
/// between workers is broken by merge order — a type where equal values can differ in
/// representation (NUMERIC `1.0` vs `1.00`, FLOAT `-0.0` vs `0.0`) would leak that order into
/// the output bytes. Applies to group-key columns and MIN/MAX arguments alike.
pub(crate) const fn parallel_safe_ty(ty: ColumnType) -> bool {
    matches!(
        ty.physical(),
        ColumnType::Bool
            | ColumnType::Int
            | ColumnType::Text
            | ColumnType::Bytes
            | ColumnType::Date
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
    )
}

/// Whether `call`'s accumulator can be split into parallel partials and merged back
/// bit-identically to the sequential fold. Requires an associative, merge-order-free
/// fold: `COUNT` is a plain tally; integer/NUMERIC `SUM` totals are exact (`i128` / decimal) —
/// a FLOAT-typed `SUM`/`AVG` reads the non-associative `f64` running total, so it stays
/// sequential; `MIN`/`MAX` qualify only over [`parallel_safe_ty`] arguments. Everything else
/// (DISTINCT, FILTER, ordered-set, statistics, collectors) keeps the sequential path.
pub(crate) fn call_is_parallel_mergeable(call: &AggregateCall) -> bool {
    use crate::ast::AggregateFunc as F;
    if call.distinct
        || call.filter.is_some()
        || call.arg2.is_some()
        || !call.order_by.is_empty()
        || call.fraction.is_some()
        || call.separator.is_some()
    {
        return false;
    }
    match call.func {
        F::Count => true,
        F::Sum => matches!(
            call.result_ty.physical(),
            ColumnType::Int | ColumnType::Numeric { .. }
        ),
        F::Min | F::Max => call
            .arg
            .as_ref()
            .is_some_and(|arg| parallel_safe_ty(arg.ty)),
        _ => false,
    }
}

/// Fold a parallel partial accumulator into `into` — the merge step of the parallel grouped
/// aggregate. Only sound for calls [`call_is_parallel_mergeable`] admits: the merged
/// state is then identical to folding both partials' input rows through [`fold_value`]
/// sequentially, in any interleaving.
///
/// # Errors
/// A call outside the mergeable set is refused loudly (an internal routing bug, never data).
pub(crate) fn merge_acc(into: &mut Acc, from: Acc, call: &AggregateCall) -> Result<(), Error> {
    use crate::ast::AggregateFunc as F;
    match call.func {
        F::Count => into.count += from.count,
        F::Sum => {
            let into_empty = into.count == 0;
            // Mirror the fold: every accumulator advances so finalize reads a consistent total
            // whichever one the result type selects. The `f64` total is merged for completeness
            // but never read here (the mergeable gate excludes FLOAT-typed SUM).
            into.sum += from.sum;
            into.int_sum = into.int_sum.wrapping_add(from.int_sum);
            into.dec_sum = match (into.dec_sum.take(), from.dec_sum) {
                (Some(a), Some(b)) => a.checked_add(&b),
                (a, None) if from.count == 0 => a,
                (None, b) if into_empty => b,
                // One side folded values but lost its exact decimal total (overflow) — the
                // merged total is lost exactly as the sequential fold would have lost it.
                _ => None,
            };
            into.count += from.count;
        },
        F::Min => {
            if let Some(value) = from.min
                && into
                    .min
                    .as_ref()
                    .is_none_or(|cur| eval::compare(&value, cur) == std::cmp::Ordering::Less)
            {
                into.min = Some(value);
            }
        },
        F::Max => {
            if let Some(value) = from.max
                && into
                    .max
                    .as_ref()
                    .is_none_or(|cur| eval::compare(&value, cur) == std::cmp::Ordering::Greater)
            {
                into.max = Some(value);
            }
        },
        _ => {
            return Err(Error::Internal(
                "aggregate is not parallel-mergeable".to_owned(),
            ));
        },
    }
    into.any_seen |= from.any_seen;
    Ok(())
}

/// Fold one row into a `COUNT(*)` accumulator — the argument-less arm of [`accumulate_row`],
/// exposed for the vectorized grouped fold, which has no row to pass. Identical to
/// that arm: every row counts, NULLs included.
pub(crate) const fn fold_count_star(acc: &mut Acc) {
    acc.count += 1;
    acc.any_seen = true;
}

/// Incremental group-by over a **pulled row stream**: per-group
/// accumulators — O(groups) memory instead of O(input). Groups are emitted in first-seen order
/// and each group's rows fold in input order, matching the materializing group-by it
/// replaces. (The spilling sort-based group-by remains the
/// bounded-memory path for huge group counts)
///
/// # Errors
/// Propagates streaming, key-evaluation, and aggregate-evaluation errors.
pub(super) fn run_group_aggregate_streamed(
    source: &mut dyn super::stream::RowSource,
    group_keys: &[TypedExpr],
    calls: &[AggregateCall],
) -> Result<Vec<Row>, Error> {
    let mut groups = GroupIndex::new();
    while let Some(row) = source.try_next()? {
        let key = group_keys
            .iter()
            .map(|k| eval_arg(k, &row))
            .collect::<Result<Vec<_>, _>>()?;
        let at = groups.find_or_create(key, calls.len());
        if let Some(accs) = groups.accs_at(at) {
            accumulate_row(accs, calls, &row)?;
        }
    }
    let mut out = Vec::with_capacity(groups.states.len());
    for (key, accs) in groups.states {
        let mut out_row = key;
        for (acc, call) in accs.into_iter().zip(calls) {
            out_row.push(finalize_aggregate(acc, call)?);
        }
        out.push(out_row);
    }
    Ok(out)
}

/// Fold **one** input row into the per-call accumulators — the single-row step of
/// [`fold_aggregates`], factored out so a streaming caller can pull rows from a source and fold
/// them one at a time instead of materializing the whole input.
#[allow(
    clippy::too_many_lines,
    reason = "flat per-aggregate accumulate dispatch; length tracks the aggregate set"
)]
pub(super) fn accumulate_row(
    accs: &mut [Acc],
    calls: &[AggregateCall],
    row: &Row,
) -> Result<(), Error> {
    use crate::ast::AggregateFunc as F;

    {
        for (acc, call) in accs.iter_mut().zip(calls) {
            // FILTER (WHERE pred): a row contributes to this aggregate only when its
            // predicate is TRUE (a FALSE or NULL result skips the row for this call alone).
            if let Some(filter) = &call.filter
                && !matches!(eval_arg(filter, row)?, ast::Value::Bool(true))
            {
                continue;
            }
            match call.func {
                // COUNT over a row value: fold the fields as one composite. A row constructor
                // always produces a value, so — unlike a scalar argument — no row is skipped;
                // what DISTINCT dedupes is the field tuple.
                F::Count if !call.row_args.is_empty() => {
                    if call.distinct {
                        let value = composite_key(&call.row_args, row)?;
                        fold_value(acc, call, value, row)?;
                    } else {
                        // Every row counts, so the tuple would be built only to be dropped. The
                        // fields are still evaluated: a failing one is the query's error whether
                        // or not the value is wanted.
                        for field in &call.row_args {
                            eval_arg(field, row)?;
                        }
                        acc.count += 1;
                        acc.any_seen = true;
                    }
                },
                F::Count if call.arg.is_none() => {
                    acc.count += 1;
                    acc.any_seen = true;
                },
                // GROUPING(...) folds no row values: its result is a function of the current
                // grouping set, written by `run_grouping_sets_aggregate_streamed` after this fold. Finalizing
                // yields the `0` placeholder ("nothing grouped away") for any other path.
                F::Grouping => {},
                // ARRAY_AGG / JSONB_AGG collect every value in input order, NULLs included — so they
                // must run before the NULL-skip below (the finalize differs: an array vs a JSON array).
                // DISTINCT drops duplicates ("not distinct" equality, so a single NULL is kept).
                F::ArrayAgg | F::JsonAgg | F::JsonbAgg => {
                    let arg = call.arg.as_ref().ok_or_else(|| {
                        Error::Internal("array_agg / jsonb_agg requires an argument".to_owned())
                    })?;
                    let value = eval_arg(arg, row)?;
                    if call.distinct {
                        // Reuse the hash-bucketed distinct index (O(1) amortized) instead of scanning
                        // every value collected so far — the linear `array_items.iter().any(...)` made
                        // ARRAY_AGG(DISTINCT) O(k²) per group. NULLs dedup too (a single NULL is
                        // kept); `distinct_hash` buckets every NULL together and `eval::compare` stays
                        // the authoritative tie-break, so a collision costs a comparison, not
                        // correctness.
                        let bucket = acc.distinct_seen.entry(distinct_hash(&value)).or_default();
                        let dup = bucket.iter().any(|seen| match (seen, &value) {
                            (ast::Value::Null, ast::Value::Null) => true,
                            (ast::Value::Null, _) | (_, ast::Value::Null) => false,
                            (a, b) => eval::compare(a, b) == std::cmp::Ordering::Equal,
                        });
                        if dup {
                            continue;
                        }
                        bucket.push(value.clone());
                    }
                    acc.collect(
                        collected_bytes(&value) + push_growth(&acc.array_items),
                        content_bytes(&value),
                    )?;
                    acc.array_items.push(value);
                    push_agg_sort_keys(acc, call, row)?;
                    acc.any_seen = true;
                },
                // JSON_OBJECT_AGG(key, value): collect the pair (key in `object_keys`, value in
                // `array_items`, positionally paired). A NULL key is an error (matching the reference
                // engine); a NULL value is kept and becomes JSON `null`. This explicit arm precedes the
                // `is_two_arg` guard below so the value is NOT treated as a numeric statistical arg.
                F::JsonObjectAgg | F::JsonbObjectAgg => {
                    let (Some(key_arg), Some(val_arg)) = (call.arg.as_ref(), call.arg2.as_ref())
                    else {
                        return Err(Error::Internal(
                            "json_object_agg requires two arguments".to_owned(),
                        ));
                    };
                    let key = eval_arg(key_arg, row)?;
                    if matches!(key, ast::Value::Null) {
                        return Err(Error::InvalidParameterValue(
                            "null value not allowed for object key".to_owned(),
                        ));
                    }
                    let value = eval_arg(val_arg, row)?;
                    acc.collect(
                        collected_bytes(&key)
                            + collected_bytes(&value)
                            + push_growth(&acc.object_keys)
                            + push_growth(&acc.array_items),
                        content_bytes(&key) + content_bytes(&value),
                    )?;
                    acc.object_keys.push(key);
                    acc.array_items.push(value);
                    acc.any_seen = true;
                },
                // The two-argument statistical aggregates (CORR/COVAR_*/REGR_*) fold over
                // (y, x) pairs; a pair contributes only when BOTH values are non-NULL, so this runs
                // before the single-value NULL-skip below.
                f if f.is_two_arg() => {
                    let (arg_y, arg_x) = (call.arg.as_ref(), call.arg2.as_ref());
                    let (Some(arg_y), Some(arg_x)) = (arg_y, arg_x) else {
                        return Err(Error::Internal(format!(
                            "aggregate {:?} requires two arguments",
                            call.func,
                        )));
                    };
                    let (y, x) = (eval_arg(arg_y, row)?, eval_arg(arg_x, row)?);
                    if matches!(y, ast::Value::Null) || matches!(x, ast::Value::Null) {
                        continue;
                    }
                    let (yf, xf) = (value_as_f64(&y), value_as_f64(&x));
                    acc.sum += yf;
                    acc.sum_sq += yf * yf;
                    acc.sum_x += xf;
                    acc.sum_x2 += xf * xf;
                    acc.sum_xy += xf * yf;
                    acc.count += 1;
                    acc.any_seen = true;
                },
                // Hypothetical-set aggregates collect the ORDER BY key tuple of every row — NULL
                // keys included, ordered later by their NULLS placement and counted in `n`.
                F::Rank | F::DenseRank | F::PercentRank | F::CumeDist => {
                    let mut tuple = Vec::with_capacity(call.ordered_set_keys.len());
                    for key in &call.ordered_set_keys {
                        tuple.push(eval_arg(&key.expr, row)?);
                    }
                    acc.collect(
                        super::ops::row_bytes(&tuple) - std::mem::size_of::<Row>()
                            + push_growth(&acc.ordered_key_tuples),
                        row_content_bytes(&tuple),
                    )?;
                    acc.ordered_key_tuples.push(tuple);
                    acc.any_seen = true;
                },
                _ => {
                    let arg = call.arg.as_ref().ok_or_else(|| {
                        Error::Internal(format!("aggregate {:?} requires an argument", call.func))
                    })?;
                    let value = eval_arg(arg, row)?;
                    fold_value(acc, call, value, row)?;
                },
            }
        }
    }
    Ok(())
}

/// Fold one already-evaluated argument `value` into `acc` — the value-level step of
/// [`accumulate_row`]'s single-argument arm, factored out so the vectorized columnar fold
/// can feed values straight off a column array in row order without materializing
/// rows, and still run **this exact code**. `row` is consulted only by a
/// `STRING_AGG … ORDER BY`'s sort keys (a no-op when the call has no `ORDER BY`, which is the only
/// shape the columnar caller sends).
///
/// Not for `GROUPING` (folds no values), `ARRAY_AGG` (keeps NULLs — folds *before* the NULL-skip
/// here), or the two-argument statistics (pair-wise NULL skip) — those fold in
/// [`accumulate_row`]'s outer match and hit an `unreachable!` arm below.
///
/// # Errors
/// Propagates sort-key evaluation errors.
pub(crate) fn fold_value(
    acc: &mut Acc,
    call: &AggregateCall,
    value: ast::Value,
    row: &Row,
) -> Result<(), Error> {
    if matches!(value, ast::Value::Null) {
        return Ok(());
    }
    // DISTINCT: fold each distinct argument value only once per group.
    // NULLs are already skipped above (SQL counts distinct non-NULL values).
    if call.distinct {
        // Past the work memory, the values wait on disk for the finalization to sort them.
        if let Some(deferred) = &acc.deferred {
            return lock(deferred)?
                .as_mut()
                .map_or(Ok(()), |deferred| deferred.push(&value));
        }
        // One look in the map, whether the value is new or not.
        let bucket = acc
            .distinct_seen
            .entry(distinct_hash(&value))
            .or_insert_with(|| Vec::with_capacity(1));
        if bucket
            .iter()
            .any(|seen| eval::compare(seen, &value) == std::cmp::Ordering::Equal)
        {
            return Ok(());
        }
        // The value, its slot in a bucket, and the bucket's entry in the map.
        let bytes = super::ops::value_bytes(&value) + DISTINCT_ENTRY_BYTES;
        bucket.push(value.clone());
        acc.distinct_bytes = acc.distinct_bytes.saturating_add(bytes);
        // The folded values and the buffer of the ones deferred share the work memory.
        let limit = *acc.distinct_limit.get_or_insert_with(|| {
            if defers_distinct(call) {
                super::spill::spill_threshold().map_or(0, |bytes| (bytes / 2).max(1))
            } else {
                0
            }
        });
        if limit != 0
            && acc.distinct_bytes > limit
            && let Some(config) = super::spill::spill_config()
        {
            // This value is folded below; the ones after it wait on disk.
            acc.deferred = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
                DeferredDistinct::new(config)?,
            ))));
        }
    }
    fold_distinct_value(acc, call, value, row)
}

/// What a value folded by a DISTINCT aggregate costs besides the value: its entry in the map of
/// buckets (key, bucket header, control byte and spare capacity).
const DISTINCT_ENTRY_BYTES: usize = 48;

/// Whether `value` is already among the values a DISTINCT aggregate folded.
fn seen_distinct(acc: &Acc, value: &ast::Value) -> bool {
    acc.distinct_seen
        .get(&distinct_hash(value))
        .is_some_and(|bucket| {
            bucket
                .iter()
                .any(|seen| eval::compare(seen, value) == std::cmp::Ordering::Equal)
        })
}

/// Whether a DISTINCT aggregate can wait for its values on disk: it folds one argument, its result
/// does not depend on the order it meets the values in, and is not the collection of them itself.
const fn defers_distinct(call: &AggregateCall) -> bool {
    use crate::ast::AggregateFunc as F;
    call.order_by.is_empty()
        && call.row_args.is_empty()
        && call.arg.is_some()
        && matches!(
            call.func,
            F::Count
                | F::Sum
                | F::Avg
                | F::Min
                | F::Max
                | F::Stddev
                | F::Variance
                | F::StddevPop
                | F::VarPop
                | F::BoolAnd
                | F::BoolOr
                | F::BitAnd
                | F::BitOr
                | F::BitXor
        )
}

/// The values a DISTINCT aggregate met after the ones it folded outgrew half the work memory,
/// written to a spill file as they come. At finalization they are sorted with the external sort
/// (bounded by the work memory), and each value met once, that was not among the values folded
/// before, is folded (see [`fold_deferred`]).
pub(super) struct DeferredDistinct {
    values: super::spill::SpillWriter,
    config: super::spill::SpillConfig,
}

/// Names a DISTINCT aggregate's spill files apart within this process.
static DISTINCT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl DeferredDistinct {
    fn new(config: super::spill::SpillConfig) -> Result<Self, Error> {
        let seq = DISTINCT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = config.dir.join(format!(
            "nusadb-spill-distinct-{}-{seq}.tmp",
            std::process::id()
        ));
        Ok(Self {
            values: super::spill::SpillWriter::create(path)?,
            config,
        })
    }

    fn push(&mut self, value: &ast::Value) -> Result<(), Error> {
        self.values.write_row(std::slice::from_ref(value))
    }
}

/// Take the lock of a deferred DISTINCT aggregate.
fn lock(
    deferred: &std::sync::Mutex<Option<DeferredDistinct>>,
) -> Result<std::sync::MutexGuard<'_, Option<DeferredDistinct>>, Error> {
    deferred
        .lock()
        .map_err(|_| Error::Internal("a DISTINCT aggregate's spill state was poisoned".to_owned()))
}

/// Hands on the rows of a finished spill file.
struct SpilledValues(super::spill::SpillReader);

impl super::stream::RowSource for SpilledValues {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        self.0.read_row()
    }
}

/// Fold the values a DISTINCT aggregate left on disk: sort them, and fold each value once unless it
/// was among the values folded before the deferral began.
fn fold_deferred(
    acc: &mut Acc,
    call: &AggregateCall,
    deferred: &std::sync::Mutex<Option<DeferredDistinct>>,
) -> Result<(), Error> {
    let Some(deferred) = lock(deferred)?.take() else {
        return Ok(());
    };
    let Some(arg) = &call.arg else {
        return Ok(());
    };
    let key = crate::planner::OrderByKey {
        expr: TypedExpr {
            kind: crate::planner::TypedExprKind::Column(0),
            ty: arg.ty,
        },
        ascending: true,
        nulls: ast::NullOrdering::Default,
    };
    let mut source = SpilledValues(deferred.values.into_reader()?);
    let mut sorted =
        super::spill_sort::sorted_rows(&mut source, std::slice::from_ref(&key), &deferred.config)?;
    drop(source);
    let empty: Row = Vec::new();
    let mut last: Option<ast::Value> = None;
    while let Some(row) = sorted.try_next()? {
        let Some(value) = row.into_iter().next() else {
            continue;
        };
        if last
            .as_ref()
            .is_some_and(|l| eval::compare(l, &value) == std::cmp::Ordering::Equal)
        {
            continue;
        }
        if !seen_distinct(acc, &value) {
            fold_distinct_value(acc, call, value.clone(), &empty)?;
        }
        last = Some(value);
    }
    Ok(())
}

/// Fold one argument value into `acc`, past any DISTINCT check.
#[allow(
    clippy::too_many_lines,
    reason = "flat per-aggregate accumulate dispatch; length tracks the aggregate set"
)]
fn fold_distinct_value(
    acc: &mut Acc,
    call: &AggregateCall,
    value: ast::Value,
    row: &Row,
) -> Result<(), Error> {
    use crate::ast::AggregateFunc as F;
    acc.any_seen = true;
    match call.func {
        F::Count => acc.count += 1,
        // GROUPING folds no row values; handled in accumulate_row's outer match, never here.
        F::Grouping => unreachable!("GROUPING is folded in the outer match arm"),
        // JSON_OBJECT_AGG collects (key, value) pairs in accumulate_row's dedicated arm, never here.
        F::JsonObjectAgg | F::JsonbObjectAgg => {
            unreachable!("JSON_OBJECT_AGG is folded in accumulate_row's dedicated arm")
        },
        F::Sum | F::Avg => {
            // Maintain every accumulator so `finalize_aggregate` reads a consistent
            // total whatever the value mix is — mixed-numeric CASE/COALESCE branches
            // can now feed one SUM/AVG, e.g. `SUM(CASE WHEN c THEN 0.5 ELSE 1
            // END)`. `sum` is the f64 total a FLOAT-typed result reads.
            acc.sum += value_as_f64(&value);
            // Exact i128 total for an INT-typed result.
            if let ast::Value::Int(i) = &value {
                acc.int_sum = acc.int_sum.wrapping_add(i128::from(*i));
            }
            // Exact decimal total for a NUMERIC-typed result. A NUMERIC-typed
            // aggregate never receives a FLOAT value (FLOAT dominates to a FLOAT
            // result), so skipping FLOAT keeps the decimal total exact whenever it
            // is the one finalize reads.
            if let Some(d) = value_as_decimal(&value) {
                let acc_dec = acc.dec_sum.unwrap_or(crate::numeric::Decimal::ZERO);
                acc.dec_sum = acc_dec.checked_add(&d);
            }
            // Field-wise total for an INTERVAL-typed result.
            if let ast::Value::Interval(iv) = &value {
                match acc.iv_sum.checked_add(iv) {
                    Some(total) => acc.iv_sum = total,
                    None => acc.iv_overflow = true,
                }
            }
            acc.count += 1;
        },
        F::Min => {
            let tie = acc.later_ties_win;
            if acc.min.as_ref().is_none_or(|cur| {
                let ord = eval::compare(&value, cur);
                ord == std::cmp::Ordering::Less || (tie && ord == std::cmp::Ordering::Equal)
            }) {
                acc.min = Some(value);
            }
        },
        F::Max => {
            let tie = acc.later_ties_win;
            if acc.max.as_ref().is_none_or(|cur| {
                let ord = eval::compare(&value, cur);
                ord == std::cmp::Ordering::Greater || (tie && ord == std::cmp::Ordering::Equal)
            }) {
                acc.max = Some(value);
            }
        },
        // STDDEV/VARIANCE (sample) and STDDEV_POP/VAR_POP (population) accumulate the
        // running sum + sum of squares + count; the statistic is computed at
        // finalization.
        F::Stddev | F::Variance | F::StddevPop | F::VarPop => {
            let f = value_as_f64(&value);
            acc.sum += f;
            acc.sum_sq += f * f;
            // Exact decimal Σx / Σx² for a NUMERIC-typed statistic (integer / NUMERIC input). A
            // FLOAT-typed statistic never receives a decimal value, so this stays `None` and the
            // f64 moments above are read at finalization.
            if let Some(d) = value_as_decimal(&value) {
                let s = acc.dec_sum.unwrap_or(crate::numeric::Decimal::ZERO);
                acc.dec_sum = s.checked_add(&d);
                let sq = acc.dec_sum_sq.unwrap_or(crate::numeric::Decimal::ZERO);
                acc.dec_sum_sq = d.checked_mul(&d).and_then(|d2| sq.checked_add(&d2));
            }
            acc.count += 1;
        },
        // STRING_AGG collects the non-NULL text values in input order; joined with
        // the separator at finalization (reuses `array_items` as the value store).
        // Without ORDER BY the values join in the order they come, straight into the result.
        F::StringAgg if call.order_by.is_empty() => {
            // What the text holds is the room it was made with, which grows by doubling.
            let (before, before_len) = acc
                .text
                .as_ref()
                .map_or((0, 0), |text| (text.capacity(), text.len()));
            let text = acc.text.get_or_insert_with(String::new);
            if !text.is_empty() || acc.count > 0 {
                text.push_str(call.separator.as_deref().unwrap_or(""));
            }
            acc.count += 1;
            match &value {
                ast::Value::Text(s) => text.push_str(s),
                other => text.push_str(&crate::display::value_text(other)),
            }
            let grown = text.capacity().saturating_sub(before);
            let size = text.len() - before_len;
            acc.collect(grown, size)?;
        },
        F::StringAgg => {
            acc.collect(
                collected_bytes(&value) + push_growth(&acc.array_items),
                content_bytes(&value),
            )?;
            acc.array_items.push(value);
            push_agg_sort_keys(acc, call, row)?;
        },
        // BOOL_AND/BOOL_OR fold the non-NULL booleans with AND / OR respectively.
        F::BoolAnd => {
            if let ast::Value::Bool(b) = value {
                acc.bool_fold = Some(acc.bool_fold.unwrap_or(true) && b);
            }
        },
        F::BoolOr => {
            if let ast::Value::Bool(b) = value {
                acc.bool_fold = Some(acc.bool_fold.unwrap_or(false) || b);
            }
        },
        // BIT_AND/BIT_OR/BIT_XOR fold the non-NULL integers bitwise. The identity is
        // all-ones for AND, 0 for OR/XOR.
        F::BitAnd => {
            if let ast::Value::Int(i) = value {
                acc.bit_fold = Some(acc.bit_fold.unwrap_or(!0) & i);
            }
        },
        F::BitOr => {
            if let ast::Value::Int(i) = value {
                acc.bit_fold = Some(acc.bit_fold.unwrap_or(0) | i);
            }
        },
        F::BitXor => {
            if let ast::Value::Int(i) = value {
                acc.bit_fold = Some(acc.bit_fold.unwrap_or(0) ^ i);
            }
        },
        // Ordered-set aggregates collect every non-NULL ordering value; the percentile/mode is
        // computed from the sorted set at finalization. (The hypothetical-set aggregates collect
        // their ORDER BY key tuple in `accumulate_row` instead, never reaching this per-value fold.)
        F::PercentileCont | F::PercentileDisc | F::Mode => {
            acc.collect(
                collected_bytes(&value) + push_growth(&acc.ordered_values),
                content_bytes(&value),
            )?;
            acc.ordered_values.push(value);
        },
        // Hypothetical-set aggregates collect their ORDER BY key tuple in accumulate_row's outer
        // match (with a per-tuple NULL-key skip) and never reach this single-value fold.
        F::Rank | F::DenseRank | F::PercentRank | F::CumeDist => {
            unreachable!("hypothetical-set aggregates fold their key tuple in the outer arm")
        },
        // ARRAY_AGG / JSONB_AGG are handled in accumulate_row's outer match (they keep NULLs, so they
        // run before the NULL-skip above) and never reach this non-NULL value path.
        F::ArrayAgg | F::JsonAgg | F::JsonbAgg => {
            unreachable!("array_agg / jsonb_agg is folded in the outer match arm")
        },
        // The two-argument statistical aggregates (CORR/COVAR_*/REGR_*) fold over
        // (y, x) pairs in accumulate_row's outer match (the pair is skipped when either
        // side is NULL) and never reach this single-value path.
        F::Corr
        | F::CovarPop
        | F::CovarSamp
        | F::RegrCount
        | F::RegrAvgx
        | F::RegrAvgy
        | F::RegrSxx
        | F::RegrSyy
        | F::RegrSxy
        | F::RegrSlope
        | F::RegrIntercept
        | F::RegrR2 => {
            unreachable!("two-argument statistical aggregates fold in the outer arm")
        },
    }
    Ok(())
}

#[allow(
    clippy::cast_precision_loss,
    reason = "numeric coercion for SUM/AVG accumulation"
)]
pub(super) fn value_as_f64(v: &ast::Value) -> f64 {
    match v {
        ast::Value::Int(i) => *i as f64,
        ast::Value::Float(f) => *f,
        ast::Value::Numeric(d) => d.to_f64(),
        _ => 0.0,
    }
}

/// Evaluate a row-value `COUNT`'s fields into the composite the accumulator folds.
///
/// The tuple rides in an `Array` because that is the one existing value shape holding a value
/// list, and both [`distinct_hash`] and [`eval::compare`] already walk it element-wise — which is
/// all a composite needs to dedupe. It is never stored, encoded, or returned: `COUNT` yields a
/// tally, so this value dies inside [`Acc::distinct_seen`]. Fields of unlike types are fine here
/// (`compare` orders across variants by rank) even though a user-visible `ARRAY[…]` would demand
/// one element type.
///
/// # Errors
/// Propagates field evaluation errors.
fn composite_key(fields: &[TypedExpr], row: &Row) -> Result<ast::Value, Error> {
    let mut values = Vec::with_capacity(fields.len());
    for field in fields {
        values.push(eval_arg(field, row)?);
    }
    Ok(ast::Value::Array(values))
}

/// A bucket hash for `DISTINCT` dedup that is consistent with [`eval::compare`]: two values that
/// compare *equal* hash to the same bucket (so they meet and dedup). It need NOT avoid collisions
/// between unequal values — the bucket scan re-checks with `compare`, so a collision only costs a
/// comparison. The subtle cases mirror `compare`:
///
/// - **Int and Numeric compare *exactly*** (scale-independent: `1` == `1.0` == `1.00`), so both hash
///   on the *exact* trailing-zero-stripped decimal `(mantissa, scale)` — NOT a lossy `f64`, which
///   would split equal high-precision values whose `mantissa as f64` rounds differently across scales.
/// - **Float** hashes on its normalized bits (`-0.0` → `0.0`); two floats compare equal iff their
///   bits match (excluding `±0`). **`NaN`** gets its own bucket: `compare`'s total order makes every
///   `NaN` equal to every other `NaN` and distinct from every number, so an isolated bucket keeps the
///   NaNs together and apart from numbers — matching the standard "all NaN are one value".
/// - Every other type hashes on a per-variant tag plus its exact `compare` key (raw `i64`/bytes/
///   string, `INTERVAL`'s canonical estimate, recursive element hashes for arrays, total-order bits
///   for vectors). Distinct variants never compare equal, so distinct tags are safe.
///
/// Residual: `compare` is *intransitive* across the Float↔exact boundary (it compares a Float to a
/// Numeric via lossy `to_f64`), so a single aggregate that mixes Float with Int/Numeric values that
/// round-equal — only reachable via a mixed-type `CASE`/`COALESCE` argument — may keep them in
/// separate buckets. Every *single-type* `DISTINCT` aggregate (the standard case; a column has one
/// type) is exact.
fn distinct_hash(v: &ast::Value) -> u64 {
    use std::hash::{Hash, Hasher};

    use ast::Value as V;
    let mut h = fast_hasher();
    // Int and Numeric share one tag and key on the exact canonical decimal so `1`, `1.0`, `1.00`
    // (and high-precision scale variants) land together.
    let exact = |d: crate::numeric::Decimal, h: &mut ahash::AHasher| {
        let d = d.trim_scale();
        1u8.hash(h);
        d.mantissa.hash(h);
        d.scale.hash(h);
    };
    match v {
        V::Int(i) => exact(crate::numeric::Decimal::from_i64(*i), &mut h),
        V::Numeric(d) => exact(*d, &mut h),
        V::Float(f) => {
            if f.is_nan() {
                2u8.hash(&mut h);
            } else {
                3u8.hash(&mut h);
                let norm = if *f == 0.0 { 0.0 } else { *f };
                norm.to_bits().hash(&mut h);
            }
        },
        V::Null => 0u8.hash(&mut h),
        V::Bool(b) => (4u8, b).hash(&mut h),
        V::Text(s) => (5u8, s).hash(&mut h),
        V::Json(s) => (6u8, s).hash(&mut h),
        // A `json` value hashes by its canonical form, as `compare` orders it.
        V::JsonText(s) => (6u8, crate::json_text::canonical(s).as_ref()).hash(&mut h),
        V::Date(d) => (7u8, d).hash(&mut h),
        V::Time(t) => (8u8, t).hash(&mut h),
        V::TimeTz(t) => (9u8, t).hash(&mut h),
        V::Timestamp(t) => (10u8, t).hash(&mut h),
        V::TimestampTz(t) => (11u8, t).hash(&mut h),
        V::Uuid(u) => (12u8, u).hash(&mut h),
        V::Macaddr(m) => (17u8, m).hash(&mut h),
        V::Macaddr8(m) => (21u8, m).hash(&mut h),
        // GEOMETRY hashes by its canonical text, matching `compare`'s text-based equality (so a
        // normalized box and its reversed input land together).
        V::Geometry(g) => (22u8, crate::geometry::format(g)).hash(&mut h),
        // Full-text values hash by their canonical text.
        V::Tsvector(s) => (23u8, s).hash(&mut h),
        V::Tsquery(s) => (24u8, s).hash(&mut h),
        V::Xml(s) => (25u8, s).hash(&mut h),
        // An enum hashes by its declaration-order ordinal, matching `compare`'s ordinal equality so
        // GROUP BY / DISTINCT bucket by the enum value (identical labels share one ordinal).
        V::Enum { ordinal, .. } => (26u8, ordinal).hash(&mut h),
        V::Inet(a) => (18u8, a).hash(&mut h),
        V::Bit(b) => (19u8, b).hash(&mut h),
        // A range hashes by its scale-normalized key bytes (its bound values are not `Hash`; the
        // normalization keeps `1.5`/`1.50` numrange bounds in one group, matching `=`).
        V::Range(r) => (20u8, crate::range::hash_bytes(r)).hash(&mut h),
        V::Bytes(b) => (13u8, b).hash(&mut h),
        // INTERVAL compares by its canonical estimate (so `1 day` == `24:00:00`); hash that.
        V::Interval(iv) => (14u8, iv.estimate_micros()).hash(&mut h),
        // Recurse so element-wise-equal arrays land together; mix in the length (compare's tiebreak).
        V::Array(items) => {
            15u8.hash(&mut h);
            items.len().hash(&mut h);
            for item in items {
                distinct_hash(item).hash(&mut h);
            }
        },
        // Vectors order by `f32::total_cmp`, where equal ⇔ identical bits — so the raw bits are safe.
        V::Vector(vec) => {
            16u8.hash(&mut h);
            vec.len().hash(&mut h);
            for x in vec {
                x.to_bits().hash(&mut h);
            }
        },
    }
    h.finish()
}

/// The value as an exact [`Decimal`] for the NUMERIC running total, or `None` for a FLOAT (a
/// NUMERIC-typed aggregate never receives one, so it is skipped rather than lossily rounded).
const fn value_as_decimal(v: &ast::Value) -> Option<crate::numeric::Decimal> {
    match v {
        ast::Value::Int(i) => Some(crate::numeric::Decimal::from_i64(*i)),
        ast::Value::Numeric(d) => Some(*d),
        _ => None,
    }
}

/// Error for a NUMERIC SUM/AVG that overflowed the `i128` mantissa. Also raised by the
/// vectorized `SUM(INT)` path, which must fail identically to the row path.
pub(crate) fn numeric_overflow() -> Error {
    Error::ArgumentOutOfDomain("numeric aggregate overflow".to_owned())
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::distinct_hash;
    use super::{
        Acc, call_is_parallel_mergeable, finalize_aggregate, finalize_hypothetical_set,
        fold_aggregates, fold_value, merge_acc, sliding_window_aggregate,
    };
    use crate::ast::Value as V;
    use crate::executor::eval;
    use crate::interval::Interval;
    use crate::numeric::Decimal;
    use crate::planner::AggregateCall;
    use nusadb_core::ColumnType;

    /// Hypothetical-set rank math over a small ordered set, matching the reference oracle:
    /// `rank`/`dense_rank` count how many (distinct) key tuples precede the hypothetical argument
    /// tuple, `percent_rank`/`cume_dist` are the corresponding ratios, and each key's `DESC` flag +
    /// `NULLS FIRST/LAST` placement decide "precede" for that column. Covers single-key (1-tuples),
    /// multi-key tuples, and NULL keys (kept and ordered by their placement, counted in `n`).
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "a flat battery of assertions over the single-key, multi-key, and NULL rank forms"
    )]
    fn hypothetical_set_ranks_the_direct_argument() {
        use crate::ast::AggregateFunc as F;
        use crate::planner::{OrderedSetKey, TypedExpr, TypedExprKind};
        // A sort key with a given direction + NULL placement; the expr is unused by finalize.
        let key = |descending: bool, nulls_first: bool| OrderedSetKey {
            expr: TypedExpr {
                kind: TypedExprKind::Column(0),
                ty: ColumnType::Int,
            },
            descending,
            nulls_first,
        };
        // ASC default (NULLS LAST) and DESC default (NULLS FIRST) single-key sort specs.
        let asc = [key(false, false)];
        let desc = [key(true, true)];
        // Build a set of 1-tuples from scalar ints (the single-key form).
        let ones = |xs: &[i64]| xs.iter().map(|&i| vec![V::Int(i)]).collect::<Vec<_>>();
        let hs = ones(&[1, 2, 3, 4, 5, 6]);
        let ties = ones(&[1, 3, 3, 5]);

        // --- Single-key form (1-tuples) — unchanged behavior. ---
        // rank(4) = 1 + count(<4) = 4; dense_rank matches (no ties among 1..6).
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(4)], &asc, &hs),
            V::Int(4)
        );
        assert_eq!(
            finalize_hypothetical_set(F::DenseRank, &[V::Int(4)], &asc, &hs),
            V::Int(4)
        );
        // percent_rank(4) = 3/6 = 0.5; cume_dist(4) = (4 + 1)/(6 + 1) = 5/7.
        assert_eq!(
            finalize_hypothetical_set(F::PercentRank, &[V::Int(4)], &asc, &hs),
            V::Float(0.5)
        );
        assert_eq!(
            finalize_hypothetical_set(F::CumeDist, &[V::Int(4)], &asc, &hs),
            V::Float(5.0 / 7.0)
        );
        // DESC flips "before": rank(4) DESC = 1 + count(>4) = 3.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(4)], &desc, &hs),
            V::Int(3)
        );
        // Argument absent from the set: above the max ASC ranks last; below the min ranks first.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(7)], &asc, &hs),
            V::Int(7)
        );
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(0)], &asc, &hs),
            V::Int(1)
        );
        // Ties (1,3,3,5): rank(3) = 2, dense_rank(3) = 2, cume_dist(3) counts ties as <= : 4/5.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(3)], &asc, &ties),
            V::Int(2)
        );
        assert_eq!(
            finalize_hypothetical_set(F::DenseRank, &[V::Int(3)], &asc, &ties),
            V::Int(2)
        );
        assert_eq!(
            finalize_hypothetical_set(F::CumeDist, &[V::Int(3)], &asc, &ties),
            V::Float(0.8)
        );
        // dense_rank(4) over ties: distinct(<4) = {1,3} = 2, so 3.
        assert_eq!(
            finalize_hypothetical_set(F::DenseRank, &[V::Int(4)], &asc, &ties),
            V::Int(3)
        );
        // Empty group (n = 0): rank/dense_rank = 1, percent_rank = 0, cume_dist = 1.
        let empty: Vec<Vec<V>> = Vec::new();
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(4)], &asc, &empty),
            V::Int(1)
        );
        assert_eq!(
            finalize_hypothetical_set(F::PercentRank, &[V::Int(4)], &asc, &empty),
            V::Float(0.0)
        );
        assert_eq!(
            finalize_hypothetical_set(F::CumeDist, &[V::Int(4)], &asc, &empty),
            V::Float(1.0)
        );

        // --- Single-key NULL handling (kept in the set and in n, placed by NULLS FIRST/LAST). ---
        // sk = 1,2,NULL,3,NULL (n = 5).
        let sk = vec![
            vec![V::Int(1)],
            vec![V::Int(2)],
            vec![V::Null],
            vec![V::Int(3)],
            vec![V::Null],
        ];
        // rank(2) ASC (NULLS LAST): NULLs sort after 2, do not precede → 1 + count(<2) = 2.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(2)], &[key(false, false)], &sk),
            V::Int(2)
        );
        // rank(2) ASC NULLS FIRST: both NULLs + value 1 precede → 4.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(2)], &[key(false, true)], &sk),
            V::Int(4)
        );
        // rank(2) DESC (default NULLS FIRST): NULLs precede → 2 NULLs + value 3 precede → 4.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(2)], &[key(true, true)], &sk),
            V::Int(4)
        );
        // rank(2) DESC NULLS LAST: NULLs sort last → only value 3 precedes → 2.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(2)], &[key(true, false)], &sk),
            V::Int(2)
        );
        // cume_dist(2) ASC: (count(<=2)=2 + 1)/(5 + 1) = 3/6 = 0.5.
        assert_eq!(
            finalize_hypothetical_set(F::CumeDist, &[V::Int(2)], &[key(false, false)], &sk),
            V::Float(0.5)
        );

        // --- Multi-key form (matches the reference oracle over mk(a,b) below). ---
        // mk = (1,10),(1,20),(2,10),(2,20),(3,5).
        let aa = [key(false, false), key(false, false)];
        let mk = vec![
            vec![V::Int(1), V::Int(10)],
            vec![V::Int(1), V::Int(20)],
            vec![V::Int(2), V::Int(10)],
            vec![V::Int(2), V::Int(20)],
            vec![V::Int(3), V::Int(5)],
        ];
        let arg = [V::Int(2), V::Int(15)];
        // rank(2,15) ORDER BY a, b = 4; dense_rank = 4; cume_dist = 4/6.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &arg, &aa, &mk),
            V::Int(4)
        );
        assert_eq!(
            finalize_hypothetical_set(F::DenseRank, &arg, &aa, &mk),
            V::Int(4)
        );
        assert_eq!(
            finalize_hypothetical_set(F::CumeDist, &arg, &aa, &mk),
            V::Float(4.0 / 6.0)
        );
        // rank(2,15) ORDER BY a, b DESC = 4 (for a=2, a row with b>15 precedes).
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &arg, &[key(false, false), key(true, true)], &mk),
            V::Int(4)
        );
        // rank(2,15) ORDER BY a DESC, b = 3.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &arg, &[key(true, true), key(false, false)], &mk),
            V::Int(3)
        );
        // rank(2,10) ORDER BY a, b = 3.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(2), V::Int(10)], &aa, &mk),
            V::Int(3)
        );
        // Exact-tuple match (2,20): rank counts only strictly-before = 4; cume_dist counts the tie = 5/6.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &[V::Int(2), V::Int(20)], &aa, &mk),
            V::Int(4)
        );
        assert_eq!(
            finalize_hypothetical_set(F::CumeDist, &[V::Int(2), V::Int(20)], &aa, &mk),
            V::Float(5.0 / 6.0)
        );

        // --- Multi-key NULL handling on the second key (mkn(a,b), n = 4). ---
        // mkn = (1,10),(2,NULL),(2,20),(3,5).
        let mkn = vec![
            vec![V::Int(1), V::Int(10)],
            vec![V::Int(2), V::Null],
            vec![V::Int(2), V::Int(20)],
            vec![V::Int(3), V::Int(5)],
        ];
        let m_arg = [V::Int(2), V::Int(15)];
        // ORDER BY a, b (b NULLS LAST): (2,NULL) sorts after (2,15) → only (1,10) precedes → rank 2.
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &m_arg, &aa, &mkn),
            V::Int(2)
        );
        // dense_rank matches (distinct precede = {(1,10)}) → 2; cume_dist = (1+1)/(4+1) = 0.4.
        assert_eq!(
            finalize_hypothetical_set(F::DenseRank, &m_arg, &aa, &mkn),
            V::Int(2)
        );
        assert_eq!(
            finalize_hypothetical_set(F::CumeDist, &m_arg, &aa, &mkn),
            V::Float(2.0 / 5.0)
        );
        // ORDER BY a, b NULLS FIRST: (2,NULL) now precedes (2,15) → (1,10),(2,NULL) precede → rank 3.
        let a_bnf = [key(false, false), key(false, true)];
        assert_eq!(
            finalize_hypothetical_set(F::Rank, &m_arg, &a_bnf, &mkn),
            V::Int(3)
        );
        assert_eq!(
            finalize_hypothetical_set(F::DenseRank, &m_arg, &a_bnf, &mkn),
            V::Int(3)
        );
        assert_eq!(
            finalize_hypothetical_set(F::CumeDist, &m_arg, &a_bnf, &mkn),
            V::Float(3.0 / 5.0)
        );
    }

    /// The hash-index invariant the streamed group-by relies on: any two keys
    /// [`crate::executor::ops::group_keys_equal`] calls equal must land in the same hash bucket.
    /// Includes the adversarial rows a naive `f64`-bits hash gets wrong:
    /// `-0.0`/`+0.0`, differing NaN payloads, and equal high-precision `Int`/`Numeric` values
    /// whose `mantissa as f64` rounds differently across scales. `Float`-vs-`Int`/`Numeric` pairs
    /// are deliberately absent: a single evaluated key expression never mixes those families
    /// (see `group_key_hash`'s scope note).
    #[test]
    fn group_key_hash_agrees_with_group_key_equality() {
        let month = V::Interval(Interval {
            months: 1,
            days: 0,
            micros: 0,
        });
        let thirty_days = V::Interval(Interval {
            months: 0,
            days: 30,
            micros: 0,
        });
        // A NaN with a non-canonical payload: equal to f64::NAN under this codebase's float
        // compare (all NaN are one group), but a different bit pattern.
        let odd_nan = f64::from_bits(f64::NAN.to_bits() | 1);
        let equal_pairs: Vec<(Vec<V>, Vec<V>)> = vec![
            (vec![V::Float(-0.0)], vec![V::Float(0.0)]),
            (vec![V::Float(f64::NAN)], vec![V::Float(odd_nan)]),
            (
                vec![V::Int(9_007_199_254_740_993)],
                vec![V::Numeric(
                    Decimal::parse("9007199254740993").expect("decimal"),
                )],
            ),
            (
                vec![V::Numeric(
                    Decimal::parse("9007199254740993").expect("decimal"),
                )],
                vec![V::Numeric(
                    Decimal::parse("9007199254740993.00").expect("decimal"),
                )],
            ),
            (
                vec![V::Int(7)],
                vec![V::Numeric(Decimal::parse("7.00").expect("decimal"))],
            ),
            (
                vec![V::Null, V::Int(3)],
                vec![V::Null, V::Numeric(Decimal::parse("3").expect("decimal"))],
            ),
            (vec![month], vec![thirty_days]),
            (
                vec![V::Array(vec![V::Int(1), V::Null])],
                vec![V::Array(vec![
                    V::Numeric(Decimal::parse("1.00").expect("decimal")),
                    V::Null,
                ])],
            ),
        ];
        for (a, b) in equal_pairs {
            assert!(
                crate::executor::ops::group_keys_equal(&a, &b),
                "precondition: {a:?} and {b:?} must be one group"
            );
            assert_eq!(
                super::group_key_hash(&a),
                super::group_key_hash(&b),
                "equal keys must hash equal: {a:?} vs {b:?}"
            );
        }
    }

    /// The bucket-hash invariant the DISTINCT dedup relies on: within a single value type — the
    /// standard case, since a column has one type — any two values that `compare` reports as *equal*
    /// must hash to the same bucket (otherwise they would never meet and would be miscounted as
    /// distinct). The bucket scan handles the reverse direction, so only this implication must hold.
    #[test]
    fn distinct_hash_agrees_with_compare_equality() {
        let num = |s: &str| V::Numeric(Decimal::parse(s).expect("decimal"));
        let iv = |s: &str| V::Interval(Interval::parse(s).expect("interval"));
        // Same-type pairs (plus the exact Int/Numeric family) that `compare` treats as equal — each
        // must share a bucket.
        let equal_pairs = [
            (V::Int(1), num("1.00")),  // int vs numeric — both exact, scale-independent
            (num("1.5"), num("1.50")), // numeric scale variants
            // The high-precision case a lossy-f64 key would split (the mantissa rounds differently
            // across scales past 2^53): exactly equal, so they must stay in one bucket.
            (num("123456789012345678"), num("123456789012345678.00")),
            (V::Float(0.0), V::Float(-0.0)), // signed zero (same Float type)
            (iv("1 day"), iv("24:00:00")),   // interval canonical estimate
            (V::Float(f64::NAN), V::Float(-f64::NAN)), // all NaN share one bucket
        ];
        for (a, b) in &equal_pairs {
            assert_eq!(
                eval::compare(a, b),
                Ordering::Equal,
                "test premise: {a:?} and {b:?} should compare equal"
            );
            assert_eq!(
                distinct_hash(a),
                distinct_hash(b),
                "compare-equal values {a:?} and {b:?} must share a bucket"
            );
        }
        // A NaN must NOT share a bucket with a real number (compare's NaN quirk would otherwise let
        // it swallow them); they stay distinct because the buckets differ.
        assert_ne!(
            distinct_hash(&V::Float(f64::NAN)),
            distinct_hash(&V::Float(5.0))
        );
        // Distinct ordinary values land in distinct buckets (a smoke check, not a correctness need).
        assert_ne!(distinct_hash(&V::Int(1)), distinct_hash(&V::Int(2)));
        assert_ne!(
            distinct_hash(&V::Text("a".into())),
            distinct_hash(&V::Text("b".into()))
        );
    }

    /// An [`AggregateCall`] over an argument of `arg_ty` (or argument-less `COUNT(*)`).
    /// The O(n) sliding-window aggregator must reproduce the from-scratch frame fold BYTE-FOR-BYTE
    /// for every supported aggregate and every ROWS frame shape — including swinging frames
    /// (`x PRECEDING … y FOLLOWING`), following-only frames (empty at the end, a jump-started low
    /// edge), preceding-only frames, and unbounded edges — over data with NULLs and negatives.
    #[test]
    #[allow(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        clippy::type_complexity,
        clippy::needless_range_loop,
        reason = "test-only index/offset arithmetic over a small fixed-size fixture"
    )]
    fn sliding_window_aggregate_matches_the_from_scratch_fold() {
        use crate::ast::AggregateFunc as F;
        let bigint = ColumnType::BigInt;
        let numeric = ColumnType::Numeric {
            precision: 30,
            scale: 4,
        };
        let n = 40usize;

        // Deterministic pseudo-random columns (no RNG) with NULLs and negatives.
        let int_rows: Vec<Vec<V>> = (0..n as i64)
            .map(|i| {
                vec![if i % 7 == 3 {
                    V::Null
                } else {
                    V::Int(((i * 37 + 11) % 50) - 25)
                }]
            })
            .collect();
        let num_rows: Vec<Vec<V>> = (0..n as i64)
            .map(|i| {
                vec![if i % 9 == 4 {
                    V::Null
                } else {
                    V::Numeric(
                        Decimal::parse(&format!("{}.{}", (i * 13) % 20, i % 10)).expect("dec"),
                    )
                }]
            })
            .collect();

        // [lo, hi] for a frame given as signed offsets from k, with frame_bounds-style clamp + empty.
        let frame = |start_off: i64, end_off: i64, k: usize| -> Option<(usize, usize)> {
            let ki = k as i64;
            let last = n as i64 - 1;
            let lo = (ki + start_off).max(0);
            let hi = (ki + end_off).min(last);
            if lo > hi {
                None
            } else {
                Some((lo as usize, hi as usize))
            }
        };
        // Swinging, preceding-only, following-only (jump start + empty tail), and unbounded edges.
        let specs: [(i64, i64); 7] = [
            (-2, 1),
            (-3, 0),
            (0, 2),
            (2, 5),
            (-5, -2),
            (-1_000_000, 0),
            (0, 1_000_000),
        ];

        let scenarios: Vec<(F, Option<ColumnType>, ColumnType, &Vec<Vec<V>>)> = vec![
            (F::Count, None, bigint, &int_rows),         // count(*)
            (F::Count, Some(bigint), bigint, &int_rows), // count(expr)
            (F::Sum, Some(bigint), bigint, &int_rows),
            (F::Min, Some(bigint), bigint, &int_rows),
            (F::Max, Some(bigint), bigint, &int_rows),
            (F::Avg, Some(bigint), numeric, &int_rows), // avg(int) -> exact NUMERIC
            (F::Sum, Some(numeric), numeric, &num_rows),
        ];

        for (func, arg_ty, result_ty, rows) in scenarios {
            let c = call(func, arg_ty, result_ty);
            for (so, eo) in specs {
                let mut got = vec![V::Null; n];
                let handled = sliding_window_aggregate(
                    &c,
                    n,
                    |k| frame(so, eo, k),
                    |pos| Ok(rows[pos][0].clone()),
                    |k, v| {
                        got[k] = v;
                        Ok(())
                    },
                )
                .expect("slide ok");
                assert!(handled, "{func:?} must be handled by the sliding path");
                for k in 0..n {
                    let expect = match frame(so, eo, k) {
                        Some((lo, hi)) => {
                            fold_aggregates(std::slice::from_ref(&c), rows[lo..=hi].iter())
                                .expect("fold")
                                .into_iter()
                                .next()
                                .expect("one value")
                        },
                        None => finalize_aggregate(Acc::default(), &c).expect("empty"),
                    };
                    assert_eq!(
                        got[k], expect,
                        "{func:?} frame ({so},{eo}) at k={k} must match the re-fold"
                    );
                }
            }
        }
    }

    fn call(
        func: crate::ast::AggregateFunc,
        arg_ty: Option<ColumnType>,
        result_ty: ColumnType,
    ) -> AggregateCall {
        AggregateCall {
            func,
            arg: arg_ty.map(|ty| crate::planner::TypedExpr {
                kind: crate::planner::TypedExprKind::Column(0),
                ty,
            }),
            result_ty,
            distinct: false,
            fraction: None,
            ordered_set_descending: false,
            hypothetical_args: Vec::new(),
            ordered_set_keys: Vec::new(),
            filter: None,
            separator: None,
            arg2: None,
            order_by: Vec::new(),
            row_args: Vec::new(),
            grouping_args: Vec::new(),
        }
    }

    /// The parallel-mergeable gate admits exactly the associative, merge-order-free
    /// folds: COUNT, INT/NUMERIC-typed SUM, MIN/MAX over byte-deterministic argument types —
    /// and refuses FLOAT SUM/AVG (non-associative f64), NUMERIC MIN/MAX (equal values can
    /// differ in spelling), DISTINCT, and FILTER.
    #[test]
    fn parallel_mergeable_gate_admits_only_order_free_folds() {
        use crate::ast::AggregateFunc as F;
        let numeric = ColumnType::Numeric {
            precision: 10,
            scale: 2,
        };
        assert!(call_is_parallel_mergeable(&call(
            F::Count,
            None,
            ColumnType::Int
        )));
        assert!(call_is_parallel_mergeable(&call(
            F::Count,
            Some(ColumnType::Float),
            ColumnType::Int
        )));
        assert!(call_is_parallel_mergeable(&call(
            F::Sum,
            Some(ColumnType::Int),
            ColumnType::BigInt
        )));
        assert!(call_is_parallel_mergeable(&call(
            F::Sum,
            Some(numeric),
            numeric
        )));
        assert!(call_is_parallel_mergeable(&call(
            F::Min,
            Some(ColumnType::Text),
            ColumnType::Text
        )));
        assert!(call_is_parallel_mergeable(&call(
            F::Max,
            Some(ColumnType::Timestamp),
            ColumnType::Timestamp
        )));
        // Refusals.
        assert!(!call_is_parallel_mergeable(&call(
            F::Sum,
            Some(ColumnType::Float),
            ColumnType::Float
        )));
        assert!(!call_is_parallel_mergeable(&call(
            F::Avg,
            Some(ColumnType::Int),
            ColumnType::Float
        )));
        assert!(!call_is_parallel_mergeable(&call(
            F::Min,
            Some(numeric),
            numeric
        )));
        assert!(!call_is_parallel_mergeable(&call(
            F::Min,
            Some(ColumnType::Float),
            ColumnType::Float
        )));
        assert!(!call_is_parallel_mergeable(&AggregateCall {
            distinct: true,
            ..call(F::Count, Some(ColumnType::Int), ColumnType::Int)
        }));
        assert!(!call_is_parallel_mergeable(&AggregateCall {
            filter: Some(crate::planner::TypedExpr {
                kind: crate::planner::TypedExprKind::Column(1),
                ty: ColumnType::Bool,
            }),
            ..call(F::Count, None, ColumnType::Int)
        }));
        assert!(!call_is_parallel_mergeable(&call(
            F::ArrayAgg,
            Some(ColumnType::Int),
            ColumnType::Array(nusadb_core::engine::ArrayElem::Int)
        )));
    }

    /// [`merge_acc`] over split partials finalizes exactly like the sequential fold over the
    /// whole value list — for every admitted call kind, every split point (including the empty
    /// prefix/suffix), NULLs included.
    #[test]
    fn merge_acc_matches_sequential_fold_at_every_split() {
        use crate::ast::AggregateFunc as F;
        let numeric = ColumnType::Numeric {
            precision: 12,
            scale: 3,
        };
        let dec = |s: &str| V::Numeric(Decimal::parse(s).unwrap());
        let cases: Vec<(AggregateCall, Vec<V>)> = vec![
            (
                call(F::Count, Some(ColumnType::Int), ColumnType::Int),
                vec![V::Int(1), V::Null, V::Int(3), V::Int(3), V::Null],
            ),
            (
                call(F::Sum, Some(ColumnType::Int), ColumnType::Int),
                vec![V::Int(5), V::Int(-7), V::Null, V::Int(i64::MAX), V::Int(1)],
            ),
            (
                call(F::Sum, Some(numeric), numeric),
                vec![dec("1.5"), V::Null, dec("-0.25"), dec("100.125")],
            ),
            (
                call(F::Min, Some(ColumnType::Int), ColumnType::Int),
                vec![V::Int(4), V::Null, V::Int(-9), V::Int(-9), V::Int(7)],
            ),
            (
                call(F::Max, Some(ColumnType::Text), ColumnType::Text),
                vec![
                    V::Text("b".into()),
                    V::Null,
                    V::Text("zz".into()),
                    V::Text("a".into()),
                ],
            ),
        ];
        for (c, values) in cases {
            let mut whole = Acc::default();
            for v in &values {
                fold_value(&mut whole, &c, v.clone(), &Vec::new()).unwrap();
            }
            let expected = finalize_aggregate(whole, &c).unwrap();
            for split in 0..=values.len() {
                let (a, b) = values.split_at(split);
                let mut left = Acc::default();
                for v in a {
                    fold_value(&mut left, &c, v.clone(), &Vec::new()).unwrap();
                }
                let mut right = Acc::default();
                for v in b {
                    fold_value(&mut right, &c, v.clone(), &Vec::new()).unwrap();
                }
                merge_acc(&mut left, right, &c).unwrap();
                let got = finalize_aggregate(left, &c).unwrap();
                assert_eq!(got, expected, "{:?} split at {split}", c.func);
            }
        }
        // COUNT(*): the argument-less tally merges as a plain sum.
        let star = call(F::Count, None, ColumnType::Int);
        let mut whole = Acc::default();
        for _ in 0..7 {
            super::fold_count_star(&mut whole);
        }
        let expected = finalize_aggregate(whole, &star).unwrap();
        let (mut left, mut right) = (Acc::default(), Acc::default());
        for _ in 0..3 {
            super::fold_count_star(&mut left);
        }
        for _ in 0..4 {
            super::fold_count_star(&mut right);
        }
        merge_acc(&mut left, right, &star).unwrap();
        assert_eq!(finalize_aggregate(left, &star).unwrap(), expected);
        // A non-mergeable call is refused loudly, never silently mis-merged.
        let avg = call(F::Avg, Some(ColumnType::Int), ColumnType::Float);
        assert!(merge_acc(&mut Acc::default(), Acc::default(), &avg).is_err());
    }
}
