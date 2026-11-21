//! External merge sort for the row-path `Sort` operator.
//!
//! Bounds the sort's working memory to ~`threshold_bytes` by streaming the input into sorted runs
//! on disk (generating a run whenever the in-memory buffer fills), then k-way merging the runs with
//! a min-heap. If the whole input fits the budget it sorts in memory and is identical to the
//! [`sort_rows`] fast path. The merged result equals the in-memory sort exactly — the same
//! [`compare_order_key`](crate::executor::eval::compare_order_key) ordering drives both run
//! generation and the merge.
//!
//! The merge is stable: rows with equal keys leave in input order, as the in-memory sort leaves
//! them.
//!
//! Like the grace hash join, this bounds the *working set* (one run + the merge heads), not
//! the final output `Vec<Row>`; end-to-end output bounding is the streaming-output phase (Fase 2).

#![allow(clippy::wildcard_imports)]

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

use super::*;
use crate::planner::OrderByKey;

/// Monotonic id for sort-run file names (process-local uniqueness; not persisted).
static SORT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// External merge sort of `input` by `keys` into a materialized `Vec<Row>`. Collects the
/// streaming [`sorted_input`] cursor; used by the row-path `Sort` operator.
///
/// # Errors
/// Propagates streaming, spill-file I/O, and key-evaluation errors.
pub(super) fn external_sort(
    input: &PhysicalOperator,
    keys: &[OrderByKey],
    config: &super::spill::SpillConfig,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    let mut sorted = sorted_input(input, keys, config, engine, txn)?;
    let mut out = Vec::new();
    while let Some(row) = sorted.try_next()? {
        out.push(row);
    }
    Ok(out)
}

/// Sort `input` by `keys` and return a **streaming** cursor over the sorted rows. Bounds
/// working memory to ~`threshold_bytes`: run generation streams the input, sorting+spilling a run
/// whenever the buffer fills; the cursor then yields rows lazily (in-memory `IntoIter` when the whole
/// input fit, else a k-way merge of the disk runs). A sort-based aggregate folds groups over
/// this without ever materializing the sorted input.
///
/// # Errors
/// Propagates streaming, spill-file I/O, and key-evaluation errors.
pub(super) fn sorted_input(
    input: &PhysicalOperator,
    keys: &[OrderByKey],
    config: &super::spill::SpillConfig,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<SortedInput, Error> {
    sorted_rows(
        super::stream::stream_op(input, engine, txn)?.as_mut(),
        keys,
        config,
    )
}

/// [`sorted_input`] over rows pulled from any `source`, which it drains before returning.
///
/// # Errors
/// Propagates source, spill-file I/O, and key-evaluation errors.
pub(super) fn sorted_rows(
    src: &mut dyn super::stream::RowSource,
    keys: &[OrderByKey],
    config: &super::spill::SpillConfig,
) -> Result<SortedInput, Error> {
    let seq = SORT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut runs = Runs::default();
    let mut buf: Vec<Row> = Vec::new();
    let mut budget = super::spill::MemBudget::new(config.threshold_bytes);
    // Keys that are not plain columns are evaluated for every row while it is sorted, a copy of
    // them beside the row.
    let key_bytes = super::ops::sort_key_bytes(keys);

    while let Some(row) = src.try_next()? {
        let bytes = super::ops::row_bytes(&row) + key_bytes;
        if !budget.admit_bytes(bytes) {
            let run = spill_run(&mut buf, keys, config, seq, runs.next_name())?;
            runs.push(run, keys, config, seq)?;
            budget.reset();
            budget.admit_bytes(bytes); // account the overflow row against the fresh buffer
        }
        buf.push(row);
    }

    // The whole input fit the budget → an in-memory sort, streamed back via `IntoIter`.
    if runs.is_empty() {
        sort_rows(&mut buf, keys)?;
        return Ok(SortedInput::Memory(buf.into_iter(), budget));
    }
    if !buf.is_empty() {
        let run = spill_run(&mut buf, keys, config, seq, runs.next_name())?;
        runs.push(run, keys, config, seq)?;
    }
    Ok(SortedInput::Merge(MergeCursor::new(
        runs.oldest_first(),
        keys,
    )?))
}

/// How many runs a sort merges at once. When that many runs of one level are on disk they are
/// merged into one run of the next level, so a sort keeps at most this many runs open per level
/// (each with its read buffer), however many it cuts.
const MERGE_FAN_IN: usize = 64;

/// The on-disk runs of one sort, by level: a run of level `l + 1` merges [`MERGE_FAN_IN`] runs of
/// level `l`, so every run of a level holds rows read before those of the level below it.
#[derive(Default)]
struct Runs {
    levels: Vec<Vec<super::spill::SpillReader>>,
    /// How many run files the sort has made, which names the next.
    made: usize,
}

impl Runs {
    const fn is_empty(&self) -> bool {
        self.made == 0
    }

    /// The name of the next run file.
    const fn next_name(&mut self) -> usize {
        self.made += 1;
        self.made
    }

    /// Add a run of level 0, merging every level that fills up.
    fn push(
        &mut self,
        run: super::spill::SpillReader,
        keys: &[OrderByKey],
        config: &super::spill::SpillConfig,
        seq: u64,
    ) -> Result<(), Error> {
        let mut carry = run;
        let mut level = 0;
        loop {
            if self.levels.len() <= level {
                self.levels.push(Vec::new());
            }
            let Some(runs) = self.levels.get_mut(level) else {
                return Ok(());
            };
            runs.push(carry);
            if runs.len() < MERGE_FAN_IN {
                return Ok(());
            }
            let full = std::mem::take(runs);
            let name = self.next_name();
            carry = merge_into_run(full, keys, config, seq, name)?;
            level += 1;
        }
    }

    /// Every run, those holding the earliest rows first, as the merge breaks ties by run.
    fn oldest_first(self) -> Vec<super::spill::SpillReader> {
        self.levels.into_iter().rev().flatten().collect()
    }
}

/// Merge `runs` (earliest rows first) into one run on disk.
fn merge_into_run(
    runs: Vec<super::spill::SpillReader>,
    keys: &[OrderByKey],
    config: &super::spill::SpillConfig,
    seq: u64,
    name: usize,
) -> Result<super::spill::SpillReader, Error> {
    let mut merge = MergeCursor::new(runs, keys)?;
    let mut writer = super::spill::SpillWriter::create(run_path(config, seq, name))?;
    while let Some(row) = merge.try_next()? {
        writer.write_row(&row)?;
    }
    writer.into_reader()
}

/// The file of run `name` of sort `seq`. It includes the process id: `seq` is a process-local
/// counter, so two processes (or two test binaries) sharing one spill directory would otherwise
/// collide on the same file name.
fn run_path(config: &super::spill::SpillConfig, seq: u64, name: usize) -> std::path::PathBuf {
    config.dir.join(format!(
        "nusadb-spill-sort-{}-{seq}-{name}.tmp",
        std::process::id()
    ))
}

/// A forward cursor over the fully-sorted rows: either an in-memory buffer (input fit the budget) or
/// a k-way merge of on-disk runs.
pub(super) enum SortedInput {
    Memory(std::vec::IntoIter<Row>, super::spill::MemBudget),
    Merge(MergeCursor),
}

impl SortedInput {
    /// The next sorted row, or `Ok(None)` at end.
    ///
    /// # Errors
    /// Propagates spill-file read / key-evaluation errors from the merge.
    pub(super) fn try_next(&mut self) -> Result<Option<Row>, Error> {
        match self {
            Self::Memory(it, budget) => {
                let row = it.next();
                if row.is_none() {
                    // Read to the end: the rows it held are gone.
                    budget.reset();
                }
                Ok(row)
            },
            Self::Merge(cursor) => cursor.try_next(),
        }
    }
}

/// Lazy k-way merge of sorted on-disk runs via a min-heap over the run heads.
pub(super) struct MergeCursor {
    runs: Vec<super::spill::SpillReader>,
    heap: BinaryHeap<Reverse<Head>>,
    keys: Vec<OrderByKey>,
}

impl MergeCursor {
    fn new(mut runs: Vec<super::spill::SpillReader>, keys: &[OrderByKey]) -> Result<Self, Error> {
        let mut heap = BinaryHeap::new();
        for run in 0..runs.len() {
            if let Some(reader) = runs.get_mut(run)
                && let Some(row) = reader.read_row()?
            {
                heap.push(Reverse(Head {
                    keys: eval_keys(keys, &row)?,
                    run,
                    row,
                }));
            }
        }
        Ok(Self {
            runs,
            heap,
            keys: keys.to_vec(),
        })
    }

    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        crate::cancel::check()?;
        let Some(Reverse(head)) = self.heap.pop() else {
            return Ok(None);
        };
        let run = head.run;
        if let Some(reader) = self.runs.get_mut(run)
            && let Some(row) = reader.read_row()?
        {
            self.heap.push(Reverse(Head {
                keys: eval_keys(&self.keys, &row)?,
                run,
                row,
            }));
        }
        Ok(Some(head.row))
    }
}

/// Sort `buf` in place, write it out as one on-disk run and clear `buf`; the run is read back from
/// the reader returned.
fn spill_run(
    buf: &mut Vec<Row>,
    keys: &[OrderByKey],
    config: &super::spill::SpillConfig,
    seq: u64,
    name: usize,
) -> Result<super::spill::SpillReader, Error> {
    sort_rows(buf, keys)?;
    let mut writer = super::spill::SpillWriter::create(run_path(config, seq, name))?;
    for row in buf.drain(..) {
        writer.write_row(&row)?;
    }
    writer.into_reader()
}

fn eval_keys(keys: &[OrderByKey], row: &Row) -> Result<Vec<OrderedKey>, Error> {
    keys.iter()
        .map(|k| {
            Ok(OrderedKey {
                value: eval::eval(&k.expr, row)?,
                ascending: k.ascending,
                nulls: k.nulls,
            })
        })
        .collect()
}

/// A run's current head row, decorated with its evaluated sort keys for ordering.
struct Head {
    keys: Vec<OrderedKey>,
    run: usize,
    row: Row,
}

impl PartialEq for Head {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Head {}
impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Head {
    /// Equal keys order by run: runs are cut from the input in order and each is sorted stably,
    /// so the merge is stable too and ties leave in input order, exactly as the in-memory sort
    /// leaves them.
    fn cmp(&self, other: &Self) -> Ordering {
        self.keys
            .cmp(&other.keys)
            .then_with(|| self.run.cmp(&other.run))
    }
}

/// One sort-key value carrying its column's `ASC`/`NULLS` directive, so a lexicographic compare of
/// `Vec<OrderedKey>` reproduces [`compare_order_key`](crate::executor::eval::compare_order_key).
struct OrderedKey {
    value: ast::Value,
    ascending: bool,
    nulls: ast::NullOrdering,
}

impl PartialEq for OrderedKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for OrderedKey {}
impl PartialOrd for OrderedKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for OrderedKey {
    fn cmp(&self, other: &Self) -> Ordering {
        eval::compare_order_key(&self.value, &other.value, self.ascending, self.nulls)
    }
}
