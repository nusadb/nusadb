//! Recursive CTE (`WITH RECURSIVE`) execution.
//!
//! A recursive CTE is evaluated to a fixpoint: run the *base* term, then repeatedly run the
//! *recursive* term — which references the CTE itself — over the rows produced by the previous
//! round, accumulating results until a round adds nothing new. The CTE is exposed to both the
//! recursive term and the outer query as a synthetic table (a [`TableId`] in the reserved high
//! range); a scan of that table reads the current working set from the thread-local registry below
//! rather than the storage engine.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use nusadb_core::TableId;

use super::Row;
use crate::error::Error;

/// The rows bound to a CTE's synthetic table: in memory, or in a spill file once they outgrew the
/// statement's work memory (see [`BoundRowsBuilder`]).
#[derive(Clone)]
pub(super) enum BoundRows {
    /// Held in memory.
    Memory(Rc<Vec<Row>>),
    /// Written to a spill file, read back by a cursor per scan; `count` rows.
    Spilled {
        file: super::spill::SharedSpill,
        count: usize,
    },
}

impl BoundRows {
    /// Rows held in memory.
    pub(super) fn memory(rows: Vec<Row>) -> Self {
        Self::Memory(Rc::new(rows))
    }

    /// How many rows are bound.
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Memory(rows) => rows.len(),
            Self::Spilled { count, .. } => *count,
        }
    }

    /// Every row, in memory.
    ///
    /// # Errors
    /// Spill-file I/O errors.
    pub(super) fn into_rows(self) -> Result<Vec<Row>, Error> {
        match self {
            Self::Memory(rows) => Ok(Rc::try_unwrap(rows).unwrap_or_else(|rows| (*rows).clone())),
            Self::Spilled { file, count } => {
                let mut out = Vec::with_capacity(count);
                let mut cursor = file.cursor()?;
                while let Some(row) = cursor.read_row()? {
                    crate::cancel::check()?;
                    out.push(row);
                }
                Ok(out)
            },
        }
    }

    /// A source handing the rows on one by one, keeping only the `columns` listed (all of them when
    /// empty).
    ///
    /// # Errors
    /// Spill-file I/O errors.
    pub(super) fn source(
        self,
        columns: Vec<usize>,
    ) -> Result<Box<dyn super::stream::RowSource>, Error> {
        Ok(match self {
            Self::Memory(rows) => Box::new(MemoryRows {
                rows,
                next: 0,
                columns,
            }),
            Self::Spilled { file, .. } => Box::new(SpilledRows {
                cursor: file.cursor()?,
                columns,
            }),
        })
    }
}

/// Keep only `columns` of `row` (all of them when empty).
fn narrowed(row: Row, columns: &[usize]) -> Row {
    if columns.is_empty() {
        row
    } else {
        columns
            .iter()
            .filter_map(|&i| row.get(i).cloned())
            .collect()
    }
}

/// [`BoundRows::source`] over rows in memory.
struct MemoryRows {
    rows: Rc<Vec<Row>>,
    next: usize,
    columns: Vec<usize>,
}

impl super::stream::RowSource for MemoryRows {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        let Some(row) = self.rows.get(self.next) else {
            return Ok(None);
        };
        self.next += 1;
        Ok(Some(narrowed(row.clone(), &self.columns)))
    }
}

/// [`BoundRows::source`] over rows in a spill file.
struct SpilledRows {
    cursor: super::spill::SpillCursor,
    columns: Vec<usize>,
}

impl super::stream::RowSource for SpilledRows {
    fn try_next(&mut self) -> Result<Option<Row>, Error> {
        crate::cancel::check()?;
        Ok(self
            .cursor
            .read_row()?
            .map(|row| narrowed(row, &self.columns)))
    }
}

/// Collects the rows to bind to a CTE's synthetic table: in memory up to the statement's work
/// memory, then, with spill-to-disk configured, in a spill file, so a CTE computed once or a
/// recursive CTE's result can outgrow memory without being held in it.
pub(super) struct BoundRowsBuilder {
    rows: Vec<Row>,
    /// What the rows held take of the work memory and the shares.
    budget: super::spill::MemBudget,
    count: usize,
    spill: Option<super::spill::SpillConfig>,
    writer: Option<super::spill::SpillWriter>,
}

/// Names the spill files of bound rows apart within this process.
static BOUND_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl BoundRowsBuilder {
    /// An empty builder, spilling past the work memory when spill-to-disk is configured.
    pub(super) fn new() -> Self {
        let spill = super::spill::spill_config();
        Self {
            rows: Vec::new(),
            budget: super::spill::MemBudget::new(spill.as_ref().map_or(0, |c| c.threshold_bytes)),
            count: 0,
            spill,
            writer: None,
        }
    }

    /// Add one row.
    ///
    /// # Errors
    /// Spill-file I/O errors.
    pub(super) fn push(&mut self, row: Row) -> Result<(), Error> {
        self.count += 1;
        if let Some(writer) = self.writer.as_mut() {
            return writer.write_row(&row);
        }
        let fits = self.budget.admit(&row);
        self.rows.push(row);
        if !fits && let Some(config) = &self.spill {
            let seq = BOUND_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = config
                .dir
                .join(format!("nusadb-spill-cte-{}-{seq}.tmp", std::process::id()));
            let mut writer = super::spill::SpillWriter::create(path)?;
            for row in self.rows.drain(..) {
                writer.write_row(&row)?;
            }
            self.budget.reset();
            self.writer = Some(writer);
        }
        Ok(())
    }

    /// The rows collected.
    ///
    /// # Errors
    /// Spill-file I/O errors.
    pub(super) fn finish(self) -> Result<BoundRows, Error> {
        Ok(match self.writer {
            Some(writer) => BoundRows::Spilled {
                file: writer.into_shared()?,
                count: self.count,
            },
            None => BoundRows::memory(self.rows),
        })
    }
}

thread_local! {
    /// The rows currently bound to each CTE synthetic table on this thread.
    static WORKING_SETS: RefCell<HashMap<u64, BoundRows>> = RefCell::new(HashMap::new());
}

/// The rows currently bound to the CTE table `id`, or `None` if `id` is not a bound CTE (an
/// ordinary table). The scan path consults this before the engine.
#[must_use]
pub(super) fn working_set(id: TableId) -> Option<BoundRows> {
    WORKING_SETS.with(|sets| sets.borrow().get(&id.0).cloned())
}

/// Bind `rows` to the CTE table `id` for the lifetime of the returned guard, restoring the
/// previous binding on drop (so nested recursive CTEs and re-entrant scans stay correct).
#[must_use]
pub(super) fn bind(id: TableId, rows: BoundRows) -> WorkingSetGuard {
    let previous = WORKING_SETS.with(|sets| sets.borrow_mut().insert(id.0, rows));
    WorkingSetGuard { id: id.0, previous }
}

/// Restores the previous working-set binding for a CTE table on drop.
pub(super) struct WorkingSetGuard {
    id: u64,
    previous: Option<BoundRows>,
}

impl std::fmt::Debug for WorkingSetGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkingSetGuard")
            .field("id", &self.id)
            .field("restores", &self.previous.as_ref().map(BoundRows::len))
            .finish()
    }
}

impl Drop for WorkingSetGuard {
    fn drop(&mut self) {
        WORKING_SETS.with(|sets| {
            let mut map = sets.borrow_mut();
            match self.previous.take() {
                Some(rows) => map.insert(self.id, rows),
                None => map.remove(&self.id),
            };
        });
    }
}
