//! In-memory budget tracking for spilling operators.
//!
//! A spilling operator (sort run-generation, hash-join partitioning, …) accumulates rows in memory
//! and asks the budget, row by row, whether the next one still fits. When it does not, the operator
//! flushes what it holds to a spill run and resets. Row sizes reuse the same estimator `work_mem`
//! uses ([`row_bytes`](super::super::ops::row_bytes)), so the two budgets agree.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::executor::ops::row_bytes;
use crate::executor::row::Row;

/// The bytes the buffering stages and the collecting aggregates of every running statement hold
/// together, and the share of the server's memory they may hold (`0`: no share is set).
static SERVER_HELD: AtomicUsize = AtomicUsize::new(0);
static SERVER_SHARE: AtomicUsize = AtomicUsize::new(0);
/// The bytes the buffering stages of every running statement hold together, and what they may
/// hold (`0`: no share is set): less than the server share, as what a stage counts takes more heap
/// than what an aggregate collects does.
static STAGES_HELD: AtomicUsize = AtomicUsize::new(0);
static STAGES_SHARE: AtomicUsize = AtomicUsize::new(0);
/// The bytes the buffering stages of one statement may hold together (`0`: no share is set).
static STATEMENT_SHARE: AtomicUsize = AtomicUsize::new(0);

/// What a stage holds before the shares are asked: a stage that has the statement's or the
/// server's share used up by others still gathers this much before it spills, so it makes progress
/// in runs of a useful size.
const STAGE_FLOOR: usize = 1 << 20;

/// Set the memory shares of one statement's stages and of every running statement's stages.
///
/// `statement` is what the buffering stages of one statement may hold together, `server` what
/// those of every running statement may hold together; `0` sets none. Past either a stage spills
/// as it would past its own work memory.
pub fn set_memory_shares(statement: usize, server: usize) {
    STATEMENT_SHARE.store(statement, Ordering::Relaxed);
    SERVER_SHARE.store(server, Ordering::Relaxed);
}

/// Set what the buffering stages of every running statement may hold together (`0` sets none).
///
/// It is within the server share ([`set_memory_shares`]), which the collecting aggregates hold
/// too. Past it a stage spills as it would past its own work memory.
pub fn set_stages_share(stages: usize) {
    STAGES_SHARE.store(stages, Ordering::Relaxed);
}

/// The bytes the buffering stages of every running statement hold now.
#[must_use]
pub fn held_by_statements() -> usize {
    SERVER_HELD.load(Ordering::Relaxed)
}

/// What the buffering stages of one statement hold together.
#[derive(Debug, Default)]
struct StatementMemory {
    held: AtomicUsize,
}

thread_local! {
    /// The statement whose stages this thread runs now ([`enter_statement`]).
    static CURRENT: std::cell::RefCell<Option<Arc<StatementMemory>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run the stages of a statement on this thread against one statement share until the returned
/// guard drops. A stage made meanwhile keeps its own hold on the share for as long as it lives. The
/// large blocks the statement allocates meanwhile count against it ([`crate::memory`]).
#[allow(
    clippy::redundant_pub_crate,
    reason = "the statement entry outside the executor enters it; the module itself is private"
)]
pub(crate) fn enter_statement() -> EnteredStatement {
    CURRENT.with(|cell| {
        cell.borrow_mut()
            .replace(Arc::new(StatementMemory::default()))
    });
    EnteredStatement {
        _large_blocks: crate::memory::enter(),
    }
}

/// Leaves the statement [`enter_statement`] entered.
#[allow(
    clippy::redundant_pub_crate,
    reason = "returned to the statement entry outside the executor; the module itself is private"
)]
#[derive(Debug)]
pub(crate) struct EnteredStatement {
    _large_blocks: crate::memory::Entered,
}

impl Drop for EnteredStatement {
    fn drop(&mut self) {
        CURRENT.with(|cell| {
            cell.borrow_mut().take();
        });
    }
}

/// Tracks the bytes an operator currently holds in memory against a fixed limit, and against the
/// statement's and the server's shares.
pub(in crate::executor) struct MemBudget {
    used: usize,
    /// Whether it is a buffering stage's, which answers to the stages share too, not a collecting
    /// aggregate's.
    stage: bool,
    /// How much of `used` the statement's and the server's counters hold: a stage adds to them
    /// in chunks of [`PUBLISH_CHUNK`], not per row, and counts the rest itself.
    published: usize,
    limit: usize,
    statement: Option<Arc<StatementMemory>>,
}

/// What a stage holds before it adds it to the shared counters.
const PUBLISH_CHUNK: usize = 256 << 10;

impl MemBudget {
    /// A budget that admits up to `limit` bytes. A `limit` of `0` admits everything (spill
    /// effectively disabled), matching the `work_mem == 0` convention, and asks no share.
    pub(in crate::executor) fn new(limit: usize) -> Self {
        Self {
            used: 0,
            stage: true,
            published: 0,
            limit,
            statement: CURRENT.with(|cell| cell.borrow().clone()),
        }
    }

    /// Account for `row` and report whether it still fits within the limit.
    ///
    /// Returns `false` when adding the row would exceed the limit, or the statement's or the
    /// server's share once the stage holds more than its floor, **and** the budget is not empty:
    /// the caller should flush the current in-memory batch, [`reset`](Self::reset), then call again.
    /// A single row larger than the whole limit is always admitted into an empty budget, so an
    /// operator can never deadlock on a row it can never make fit.
    pub(in crate::executor) fn admit(&mut self, row: &Row) -> bool {
        self.admit_bytes(row_bytes(row))
    }

    /// [`admit`](Self::admit) for `bytes` the caller measured.
    pub(in crate::executor) fn admit_bytes(&mut self, bytes: usize) -> bool {
        if self.limit != 0 && self.used != 0 {
            let after = self.used.saturating_add(bytes);
            // The shares are asked only when the bytes would be added to them, once a chunk: what
            // the other stages hold changes the counters in chunks too.
            let publishes = (self.used - self.published).saturating_add(bytes) >= PUBLISH_CHUNK;
            // A statement past its share of large values spills what it holds, as it would past
            // its work memory.
            if after > self.limit
                || (publishes && after > STAGE_FLOOR && !self.shares_allow(bytes))
                || crate::memory::poll().is_err()
            {
                return false;
            }
        }
        self.hold(bytes);
        true
    }

    /// Whether the statement's and the server's shares have room for `bytes` more.
    fn shares_allow(&self, bytes: usize) -> bool {
        let more = (self.used - self.published).saturating_add(bytes);
        let statement = STATEMENT_SHARE.load(Ordering::Relaxed);
        if statement != 0
            && let Some(held) = &self.statement
            && held.held.load(Ordering::Relaxed).saturating_add(more) > statement
        {
            return false;
        }
        let stages = STAGES_SHARE.load(Ordering::Relaxed);
        if self.stage
            && stages != 0
            && STAGES_HELD.load(Ordering::Relaxed).saturating_add(more) > stages
        {
            return false;
        }
        let server = SERVER_SHARE.load(Ordering::Relaxed);
        server == 0 || SERVER_HELD.load(Ordering::Relaxed).saturating_add(more) <= server
    }

    fn hold(&mut self, bytes: usize) {
        self.used = self.used.saturating_add(bytes);
        let more = self.used - self.published;
        if self.limit != 0 && more >= PUBLISH_CHUNK {
            SERVER_HELD.fetch_add(more, Ordering::Relaxed);
            if self.stage {
                STAGES_HELD.fetch_add(more, Ordering::Relaxed);
            }
            if let Some(held) = &self.statement {
                held.held.fetch_add(more, Ordering::Relaxed);
            }
            self.published = self.used;
        }
    }

    /// Forget the accumulated bytes (call after flushing a batch to disk).
    pub(in crate::executor) fn reset(&mut self) {
        self.release();
        self.used = 0;
    }

    fn release(&mut self) {
        if self.published != 0 {
            SERVER_HELD.fetch_sub(self.published, Ordering::Relaxed);
            if self.stage {
                STAGES_HELD.fetch_sub(self.published, Ordering::Relaxed);
            }
            if let Some(held) = &self.statement {
                held.held.fetch_sub(self.published, Ordering::Relaxed);
            }
        }
        self.published = 0;
    }

    /// Bytes currently accounted for.
    #[cfg(test)]
    pub(in crate::executor) const fn used(&self) -> usize {
        self.used
    }
}

/// What a collecting aggregate holds of the server's share, given back when it is dropped. It
/// answers to no statement share and no work memory: what it collects is its result, held to the
/// size limit of one value by the aggregate. A clone holds nothing: it is a new accumulator.
#[derive(Debug, Default)]
pub(in crate::executor) struct CollectHold(Option<MemBudget>);

impl Clone for CollectHold {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl CollectHold {
    /// Take `bytes` more: `false` once the server's share has no room for them and the aggregate
    /// holds more than its floor.
    pub(in crate::executor) fn admit(&mut self, bytes: usize) -> bool {
        self.0
            .get_or_insert_with(|| MemBudget {
                statement: None,
                stage: false,
                ..MemBudget::new(usize::MAX)
            })
            .admit_bytes(bytes)
    }

    /// The bytes it holds.
    pub(in crate::executor) fn held(&self) -> usize {
        self.0.as_ref().map_or(0, |budget| budget.used)
    }
}

impl Drop for MemBudget {
    fn drop(&mut self) {
        self.release();
    }
}

impl std::fmt::Debug for MemBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemBudget")
            .field("used", &self.used)
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast;

    fn row(int_cols: usize) -> Vec<ast::Value> {
        (0..int_cols)
            .map(|i| ast::Value::Int(i64::try_from(i).unwrap_or_default()))
            .collect()
    }

    #[test]
    fn admits_until_the_limit_then_refuses() {
        let one = row_bytes(&row(1));
        // Room for exactly two such rows.
        let mut budget = MemBudget::new(one * 2);
        assert!(budget.admit(&row(1)), "first row fits");
        assert!(budget.admit(&row(1)), "second row fits exactly");
        assert!(!budget.admit(&row(1)), "third row overflows");
        assert_eq!(budget.used(), one * 2, "the refused row is not accounted");
    }

    #[test]
    fn a_single_oversized_row_is_admitted_into_an_empty_budget() {
        let mut budget = MemBudget::new(1); // smaller than any row
        assert!(
            budget.admit(&row(4)),
            "an empty budget must admit one row even if it alone exceeds the limit"
        );
        assert!(!budget.admit(&row(1)), "but then the next row overflows");
    }

    #[test]
    fn reset_clears_the_accounting() {
        let mut budget = MemBudget::new(row_bytes(&row(1)) * 2);
        assert!(budget.admit(&row(1)));
        budget.reset();
        assert_eq!(budget.used(), 0);
        assert!(budget.admit(&row(1)));
        assert!(budget.admit(&row(1)));
    }

    #[test]
    fn zero_limit_admits_everything() {
        let mut budget = MemBudget::new(0);
        for _ in 0..1000 {
            assert!(budget.admit(&row(8)), "limit 0 never refuses");
        }
    }
}
