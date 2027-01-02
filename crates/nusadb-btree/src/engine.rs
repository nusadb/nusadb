//! The treaty implementation: tables as clustered B-link trees, **MVCC with undo versions and
//! read views**.
//!
//! Every leaf value carries a [`RowMeta`] header (`xmin`, `xmax`, undo pointer); superseded
//! versions live in the engine's undo arena; readers resolve visibility through a [`ReadView`]
//! (see [`crate::mvcc`]). Snapshot discipline matches the one the engine has always
//! exposed: `READ COMMITTED` /
//! `READ UNCOMMITTED` take a **fresh view at every read** (statement-level), `REPEATABLE READ` /
//! `SERIALIZABLE` pin the view taken at `BEGIN`. `REPEATABLE READ` is snapshot isolation (write
//! skew permitted — snapshot isolation's documented contract). `SERIALIZABLE` adds a **row-level read-write
//! antidependency check**, extended to key ranges: a transaction records what it reads (the rows
//! and the table for a full scan, the key range for an index scan) and, at commit, aborts (40001)
//! if a concurrent transaction that committed after its snapshot wrote into it: a changed or
//! deleted row it read, or a new row (a phantom) in a table it scanned or a key range it read.
//! This prevents write skew, the Hermitage `G2` anomaly, over existing and new rows alike.
//! Write-write conflicts are **no-wait** and **first-updater-wins at every isolation level** (the
//! OCC discipline):
//! writing over a row whose newest version was written by a concurrent (still-active) transaction,
//! **or by any transaction the writer's snapshot cannot see**, raises `SerializationConflict`
//! (SQLSTATE 40001) instead of blocking or silently last-writer-wins. Write admission checks the
//! same snapshot the statement reads with: `REPEATABLE READ` and `SERIALIZABLE` keep the one taken
//! at `BEGIN`, so a row committed after the transaction began is a conflict, while `READ COMMITTED`
//! and `READ UNCOMMITTED` take a fresh one at the start of each statement, so only a row committed
//! after the current statement began is. Either way a `v = v + 1` computed from a read that went
//! stale under the statement aborts-and-retries rather than losing the concurrent update.
//!
//! `ROLLBACK` / `ROLLBACK TO SAVEPOINT` restore the exact previous **encoded** leaf entries
//! (header included), so an aborted transaction leaves no version behind — which is precisely
//! what lets [`ReadView::sees`] equate "ended and present" with "committed".
//!
//! Remaining phase limitations (each owned later): not durable, no secondary-index treaty
//! methods, the undo arena and deleted rows are reclaimed by purge, and a tuple must
//! fit one leaf after the [`mvcc::META`] header.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Seek;
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use nusadb_core::engine::{
    AlterOp, IndexDef, IndexKind, IsolationLevel, LockedRow, RowLockMode, ScanDirection,
    SequenceChange, SequenceDef, SequenceRestart, SharedTuple, TableDef, TableLockMode, TableStats,
    Tid, TupleScan,
};
use nusadb_core::{
    Constraint, ConstraintKind, Error, FkAction, ForeignKeyDef, IndexId, PageStore, Result,
    SchemaId, SequenceId, SlotIdx, TableId, TableSchema, TxnId,
};
use nusadb_wal::{WalRecord, WalWriter};

use crate::crypt::{DataKey, KeyCheck, MasterKey, err_at, io_at, io_from_to};
use crate::idhash::{IdMap, IdSet};
use crate::keytree::{self, KeyTree};
use crate::mvcc::{self, ReadView, RowMeta, UndoVersion};
use crate::store::{PageFile, PagedStore};
use crate::tree::{ClusteredTree, PageWalk};
use crate::wal::{self, LoggedOp};

use gate::ReclaimGate;

mod gate;
mod prepared;
mod uncommitted;

pub use prepared::{DEFAULT_MAX_PREPARED_TRANSACTIONS, MAX_GID_BYTES};

/// Tuple bytes one batch-insert log record carries at most; a batch of larger total is logged as
/// several records. Half the reader's record cap leaves room for framing and a row that does
/// not compress.
const BATCH_LOG_BYTES: usize = nusadb_wal::MAX_RECORD_BYTES / 2;

/// Index entries an index insert applies under one hold of the index write latch, recording their
/// undo entries under one transaction lock and their log records under one log lock. Large enough
/// that the per-entry lock round trips vanish from a bulk load, small enough that the latch is
/// handed back to readers well within a millisecond.
const INDEX_INSERT_RUN: usize = 256;

/// The largest user tuple the engine accepts.
///
/// A tuple past one leaf entry lives in an overflow chain; this bound keeps a single row well
/// inside one log record and one checkpoint image record, and a larger one is refused loudly
/// rather than silently truncated.
pub const MAX_USER_TUPLE: usize = 32 * 1024 * 1024;

/// Bytes charged per written row *on top of* its logical tuple length, so the per-transaction write
/// ceiling reflects the row's real retained footprint rather than only its logical bytes. Each write
/// keeps, until commit: the stored version's MVCC header ([`mvcc::META`], 24 B), a page slot entry
/// plus page fragmentation, and an undo-log record for rollback. For a narrow row this fixed cost
/// dominates — charging only `tuple.len()` under-counts the true footprint several-fold, letting
/// millions of tiny rows accumulate before the ceiling trips (that was the residual `COPY`/narrow-row
/// OOM path after streaming fixed the parse side). Charging a deliberately conservative over-estimate
/// makes the ceiling abort early (safe) rather than late (OOM); it is a safety bound, not an exact
/// accountant.
#[allow(
    clippy::redundant_pub_crate,
    reason = "pub(crate) is required so the crate's #[cfg(test)] modules — siblings of this private \
              `engine` module, not descendants — can reference the charge overhead to compute test \
              ceilings; the lint misfires because the enclosing module is private"
)]
pub(crate) const PER_ROW_WRITE_OVERHEAD: u64 = mvcc::META as u64 + 40;

/// How many rows one incremental [`BtreeEngine::purge`] batch reclaims before releasing the table
/// writer latch and reclamation gate, so concurrent writers interleave instead of stalling for a
/// whole pass. Bounds the per-batch latch hold to a few milliseconds at the measured
/// ~2 microseconds-per-version reclaim cost, while keeping the per-batch re-descend overhead
/// negligible against the reclaim work.
#[allow(
    clippy::redundant_pub_crate,
    reason = "pub(crate) so the crate's multi-batch purge tests can size a table past one batch"
)]
pub(crate) const PURGE_ROW_BATCH: usize = 4096;

/// The durable-log handle: the framing writer plus a second handle to the same file for the
/// commit-point fsync (the writer owns its handle exclusively). The fsync handle is shared behind an
/// `Arc` so a committer can take it out to fsync outside the writer lock with a cheap reference-count
/// bump, rather than duplicating the file descriptor (a syscall pair) on every commit.
struct Wal {
    writer: WalWriter<File>,
    sync: Arc<File>,
    /// The log file's path; the checkpoint derives its image paths (`<path>.ckpt`,
    /// `<path>.ckpt.tmp`) from it.
    path: std::path::PathBuf,
}

impl std::fmt::Debug for Wal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wal").finish_non_exhaustive()
    }
}

/// The clustered B-link/B+tree engine (MVCC read views + durable redo WAL; sharded latching).
///
/// [`BtreeEngine::new`] is in-memory (tests, scratch work); [`BtreeEngine::open`] is durable —
/// every committed transaction survives `kill -9` (see [`crate::wal`]). See the crate docs for
/// the design shape.
///
/// # Latching discipline (the global `Mutex<State>` is gone)
///
/// State is sharded into independently locked domains; an operation takes only the domains it
/// touches, each for the shortest span that preserves its invariant. To make deadlock impossible
/// every path acquires **nested** locks in this fixed rank order (taking a later-rank lock while
/// holding an earlier one is allowed; the reverse is never done — sequential acquire-release of
/// any ranks is always fine):
///
/// 1. `commit_gate` — commits only
/// 2. `catalog` (`RwLock`) — DML/readers hold `read` for the whole call (schema stability),
///    DDL holds `write` (drains every in-flight operation)
/// 3. `TableState::write` (per table) — tree writes; never two tables at once
/// 4. `IndexState::data` (per index, `RwLock`) — never two indexes at once
/// 5. `dropped` — the purge queue of dropped trees; `retired`, the queue of overflow chains
///    awaiting reclamation, ranks here too (taken under a table latch, and by purge before the
///    reclamation gate, never after it)
/// 6. `txns`: transaction + lock manager (O(1) critical sections); `scan_views`, the registry
///    of open streaming scans, is taken under it or alone, and a scan's own state lock is taken
///    with neither held (a writer drains its transaction's open scans before its other locks;
///    `index_insert` / `index_delete` drain index streams holding only `catalog` read, and a
///    draining index stream then takes `IndexState::data` read and `reclaim` read, in rank order)
/// 7. `seqs` — sequences
/// 8. `reclaim` (`RwLock`) — the undo arena, doubling as the **reclamation gate**: every
///    chain-walking reader holds `read` across its walk; purge holds `write` while freeing
///    arena slots or deallocating dropped trees' pages, so a stale leaf pointer can never chase
///    a recycled slot and a latch-free scan can never touch a freed page
/// 9. `wal` — appends; **every logged operation appends while still holding the latch of the
///    object it mutated** (table/index/catalog/sequence), so per-object log order equals apply
///    order and replay converges
///
/// Readers never latch trees: B-link descent (right-link chase, Lehman–Yao publish order) keeps
/// a concurrent split structurally safe, page reads/writes are atomic in the store, and MVCC
/// stamps hide uncommitted versions. A transaction leaves `active` only **after** its outcome is
/// fully applied (commit: after the group fsync; abort: after the undo completes) — a
/// [`ReadView`] equates "ended and present" with committed, so the order is load-bearing.
#[derive(Debug, Default)]
pub struct BtreeEngine {
    /// Shared with every open streaming scan, which reads pages after the call that opened it.
    store: Arc<PagedStore>,
    /// Signalled whenever a transaction leaves `active` and whenever admission resumes. `begin`
    /// waits on it while admission is paused; a checkpoint that pauses admission waits on it for
    /// the active set to drain. Always used with the `txns` mutex.
    txn_ended: Condvar,
    /// Lock-free mirror of "admission is paused" for callers that must not block: set while at
    /// least one pausing checkpoint holds new transactions, cleared when the last one resumes.
    admission_paused_flag: AtomicBool,
    /// Rank 2: tables, indexes, constraints, namespaces, stats — the schema. DML holds `read`
    /// (fully parallel), DDL holds `write`.
    catalog: RwLock<Catalog>,
    /// Rank 5: trees of committed-dropped tables awaiting page reclamation by purge. An
    /// entry is removed on rollback (the drop was undone) or once purge frees the pages.
    dropped: Mutex<Vec<DroppedPages>>,
    /// Overflow chains rows stopped referencing, queued for purge: freed once the transaction
    /// that retired them is settled, so no reader can still hold a stub that pointed at them.
    retired: Mutex<Vec<RetiredPages>>,
    /// Rank 6: the transaction + lock manager.
    txns: Mutex<TxnDomain>,
    /// Rank 7: sequences. **Non-transactional** counters: every advance is fsynced to
    /// the log before the value escapes, and rollback never rewinds one (gap semantics).
    seqs: Mutex<SeqDomain>,
    /// Rank 8: the undo arena behind the reclamation gate (see the struct docs). Shared with every
    /// open streaming scan, which takes the gate for each batch it reads.
    reclaim: Arc<ReclaimGate>,
    /// The read views of the streaming scans open right now. Purge treats each as pinned, so a
    /// version, an overflow chain or a dropped tree a scan may still reach is never freed under it,
    /// even after its transaction moved on to a fresh statement view. Taken after `txns`.
    scan_views: Arc<Mutex<ScanViews>>,
    /// Rank 1: makes [`SERIALIZABLE` antidependency check → commit-marker append → `staged`
    /// insert] atomic across committers. Without it two symmetric write-skew transactions could
    /// each pass the check before either stages — the check must observe every earlier
    /// committer as staged or committed.
    commit_gate: Mutex<()>,
    /// `None` = in-memory engine; `Some` = durable, logging to the WAL file (rank 9).
    wal: Option<Mutex<Wal>>,
    /// Coalesces concurrent committers' `fsync`s into shared ones: the durability
    /// point runs OUTSIDE every engine latch, so one `fsync` serves every commit staged while
    /// it was in flight — the fix for durable write throughput shrinking as workers grow.
    group: nusadb_wal::GroupCommit,
    /// Monotonic committed-data-change counter: bumped by every commit that wrote, so
    /// the SQL result cache can validate a cached result cheaply. Never persisted — recovery
    /// restarting it at zero is fine because the cache is empty then too.
    data_version: AtomicU64,
    /// Optional ceiling (bytes) on one transaction's uncommitted row writes. `None` (the default)
    /// imposes no limit and leaves behavior unchanged; `Some(limit)` makes a transaction whose row
    /// writes would exceed `limit` fail loudly with [`Error::OutOfMemory`] and abort — so a single
    /// oversized transaction (e.g. a multi-million-row bulk load into the in-memory page store)
    /// cannot grow until the OS OOM-kills the whole server, taking every client down with it. Set
    /// once at construction via [`BtreeEngine::with_max_txn_write_bytes`].
    max_txn_write_bytes: Option<u64>,
    /// Optional ceiling (bytes) on what the engine holds that no eviction can release: pages
    /// changed since the last checkpoint plus secondary index entries. It also bounds the page
    /// cache, whose clean pages are evicted to stay under it. `None` (the default) imposes no limit.
    /// With `Some(limit)`, a row `insert` or `update` that would start with that footprint at the
    /// limit fails with [`Error::OutOfMemory`] before touching anything; a write already under way
    /// always completes. `DELETE`, `TRUNCATE`, index builds and purge are not refused, so space can
    /// always be freed. Set once at construction via [`BtreeEngine::with_max_total_resident_bytes`].
    max_total_resident_bytes: Option<u64>,
    /// Where each checkpoint archives the log segment it truncates and the image it publishes,
    /// so the database can later be restored to any moment those segments cover. `None` keeps
    /// no archive (the default).
    wal_archive: Option<std::path::PathBuf>,
    /// Backups under way. While any is, a checkpoint leaves the page segments it no longer needs
    /// on disk (the next checkpoint without one removes them), so a backup copying the segments
    /// of an image never finds one gone. Checkpoints take it around their removal.
    backups: Mutex<usize>,
    /// The last log position recovery accepted at open: everything durable for a plain open,
    /// the cut point for a bounded one.
    recovered_up_to: u64,
    /// The time stamped on the last commit recovery accepted at open, `0` when it accepted
    /// none past the image.
    recovered_commit_ms: u64,
    /// A standby: the engine applies log segments shipped from a primary and refuses to commit
    /// writes of its own or advance a sequence, so its history stays the primary's.
    standby: AtomicBool,
    /// The highest ended transaction id among the records recovered at open or applied since:
    /// on a standby, the id its own image is stamped with, since that id has ended on the
    /// primary and can never be reused or rolled back there.
    last_applied_txn: AtomicU64,
    /// Set, with the error that caused it, when a storage error struck in the middle of a change
    /// to the trees, an index or an undo: memory may then disagree with the log, so the engine
    /// refuses all further work (and above all never checkpoints) until it is restarted, which
    /// rebuilds it from its log and last image.
    fault: Mutex<Option<String>>,
    /// Whether `fault` is set: checked on every operation without taking its lock.
    faulted: AtomicBool,
    /// Set when an apply replayed records into memory but could not make them durable in the
    /// standby's log: memory is ahead of the log, and every further apply is refused until a
    /// restart replays the log afresh.
    apply_failed: AtomicBool,
    /// DST fault point (compiled only under the `dst-fault` feature — never in production
    /// builds): when armed, the next group-leader fsync reports failure AFTER the buffer
    /// reached the file, modeling the fsyncgate shape (the kernel had the bytes, `fsync`
    /// said no, the record can still hit disk) that black-box fault injection cannot time —
    /// a device-level error always breaks the *append* first, taking the recoverable path.
    #[cfg(feature = "dst-fault")]
    dst_fail_next_fsync: AtomicBool,
    /// DST fault point (compiled only under `dst-fault`): when armed, the next WAL append reports
    /// ENOSPC (`StorageFull`) WITHOUT writing the record — modeling a disk-full write syscall that
    /// fails *before* acknowledging. This is the categorically different shape from
    /// `dst_fail_next_fsync` (there the bytes reached the file; here nothing does), and it drives
    /// the commit/abort disk-full paths: a failed commit-marker append must leave nothing staged
    /// and roll the transaction back cleanly, never stranding it in `active`. One-shot: the flag
    /// clears when it fires, so recovery and later commits append normally.
    #[cfg(feature = "dst-fault")]
    dst_fail_next_wal_append: AtomicBool,
    /// How many prepared transactions may wait at once (`0` refuses `PREPARE TRANSACTION`).
    max_prepared: prepared::PreparedLimit,
    /// The database's data key when it is encrypted: the log, the image and the page segments
    /// are sealed under it (see [`crate::crypt`]). `None` for an unencrypted database and the
    /// in-memory engine.
    data_key: Option<Arc<DataKey>>,
    /// Whether the database's data format allows index names that repeat across schemas (format 4
    /// or 5, see [`crate::format::PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION`]). Raised, and recorded
    /// on disk, before the first index takes a name another schema's index holds.
    schema_index_names: AtomicBool,
    /// Whether the database's data format allows `json` values kept as their input text (format 6
    /// or 7, see [`crate::format::PLAIN_JSON_TEXT_FORMAT_VERSION`]). Raised, and recorded on disk,
    /// before a durable table with a `json` column is created or given one, and at open when one
    /// exists.
    json_text: AtomicBool,
    /// Whether the database's data format allows SQL catalogs that file types, domains and
    /// materialized views by schema (format 8 or 9, see
    /// [`crate::format::PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION`]). Raised, and recorded on disk,
    /// before the table [`nusadb_core::engine::SCHEMA_TYPE_NAMES_CATALOG`] is created, and at open
    /// when it exists.
    schema_type_names: AtomicBool,
    /// Where a requested full rewrite stands (see [`BtreeEngine::request_full_rewrite`]):
    /// [`NO_FULL_REWRITE`], [`FULL_REWRITE_REQUESTED`] or [`FULL_REWRITE_WRITTEN`]. Kept in memory
    /// only: a restart forgets a request, which costs disk space, never data.
    full_rewrite: AtomicU8,
}

/// No full rewrite is due.
const NO_FULL_REWRITE: u8 = 0;
/// The next checkpoint writes every live page into one new segment.
const FULL_REWRITE_REQUESTED: u8 = 1;
/// A full rewrite was written; the checkpoint after it removes the segments it replaced.
const FULL_REWRITE_WRITTEN: u8 = 2;

/// Whether the table `name` of `schema` is the one whose presence says the SQL catalogs file
/// types, domains or materialized views by schema, which only a release reading
/// [`crate::format::PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION`] or newer reads correctly.
fn marks_schema_type_names(schema: &str, name: &str) -> bool {
    schema == nusadb_core::PUBLIC_SCHEMA && name == nusadb_core::engine::SCHEMA_TYPE_NAMES_CATALOG
}

/// Whether a column of type `ty` may hold a `json` value kept as its input text, which only a
/// release reading [`crate::format::PLAIN_JSON_TEXT_FORMAT_VERSION`] or newer can read. `jsonb`
/// keeps the normalized form every release reads.
const fn holds_json_text(ty: nusadb_core::ColumnType) -> bool {
    matches!(ty, nusadb_core::ColumnType::Json)
}

/// How [`BtreeEngine::open_with`] opens a database.
#[derive(Debug, Clone, Default)]
pub struct OpenOptions {
    /// The checkpoint archive (see [`BtreeEngine::open_with_archive`]).
    pub archive: Option<std::path::PathBuf>,
    /// Open as a standby (see [`BtreeEngine::open_standby`]).
    pub standby: bool,
    /// The master key: an encrypted database opens only with the key its data key was sealed
    /// under, a database that holds nothing yet is created encrypted, and an unencrypted one
    /// that holds data is refused. `None` opens unencrypted databases only.
    pub master_key: Option<Arc<MasterKey>>,
}

/// The schema domain (rank 2): everything DDL-shaped. The `RwLock` around it is the
/// schema-stability latch: a DML call holds `read` while it resolves a table or index and while it
/// changes what it resolved, so the object cannot be dropped from under it, and DDL takes `write`
/// and thereby drains those operations. Index insert runs are the exception: a run holds `read`
/// only to resolve its index and take the index latch, then lets the catalog go, so DDL is not held
/// off by a large batch. The index latch carries the guarantee instead: a drop (or the rollback that
/// removes a new index) takes it before it queues the index's trees and logs the removal, so it
/// waits for the run in flight, and the next run finds the index gone (see `index_insert_run`).
#[derive(Debug, Default)]
struct Catalog {
    /// Roots (and next row ids) a physical image declared for tables not yet created during
    /// its replay: the `CreateTable` that follows opens the tree at that root instead of
    /// creating an empty one, and resumes row ids past the rows the pages hold.
    pending_roots: HashMap<u64, (u64, u64)>,
    /// Image only: index roots (entries tree, row-to-key map) named by `IndexRoot` records,
    /// taken by the `CreateIndex` that follows.
    pending_index_roots: HashMap<u64, (u64, u64)>,
    tables: HashMap<u64, TableState>,
    by_name: HashMap<(String, String), u64>,
    next_table_id: u64,
    /// Secondary indexes by id: sorted entries `key bytes → row-ids`, payload = row-id.
    indexes: HashMap<u64, IndexState>,
    /// Index ids by the schema of their table and their name: an index takes its name in its
    /// table's schema, so two schemas may each hold an index of one name.
    idx_by_name: HashMap<(String, String), u64>,
    next_index_id: u64,
    /// `PRIMARY KEY` / `UNIQUE` constraints per table (the catalog family): each is backed
    /// by a unique index whose byte-level check is exempted (the SQL layer's scan-based
    /// checks own the constraint semantics).
    constraints: HashMap<u64, Vec<UniqueState>>,
    /// `CHECK` constraints per table: name + opaque predicate bytes (the SQL layer evaluates).
    checks: HashMap<u64, Vec<CheckState>>,
    /// `FOREIGN KEY`s by (globally unique) constraint name.
    foreign_keys: HashMap<String, FkState>,
    /// `ANALYZE` statistics per table (opaque per-column bytes; the engine never decodes them).
    stats: HashMap<u64, TableStats>,
    /// SQL schemas (namespaces) by id → name. Rollback-aware DDL.
    namespaces: HashMap<u64, String>,
    ns_by_name: HashMap<String, u64>,
    next_namespace_id: u64,
    /// Table ids created as session temporary tables (non-durable): their row/index/catalog
    /// operations are never written to the WAL and are excluded from the checkpoint image, so they
    /// never survive recovery/restart. Empty in the common all-durable case.
    nondurable_tables: HashSet<u64>,
    /// Namespace ids created as session temp schemas (non-durable), with the same WAL/checkpoint
    /// exclusion as [`Self::nondurable_tables`].
    nondurable_namespaces: HashSet<u64>,
    /// The DDL of transactions that have not ended, so every other transaction keeps resolving
    /// the committed catalog (see [`uncommitted`]).
    uncommitted: Mutex<uncommitted::UncommittedDdl>,
    /// Whether `uncommitted` may hold an entry, so resolution skips its lock when no DDL is in
    /// flight.
    has_uncommitted: AtomicBool,
    /// Whether `uncommitted` may hold a change of a running transaction to mask from others (as
    /// opposed to only the history reads are checked against), so name resolution skips the
    /// lock while nothing is being changed.
    has_pending_ddl: AtomicBool,
    /// The highest schema version each altered table has been given since the engine opened.
    /// A rolled-back `ALTER` puts the table back on its previous version, and the next `ALTER`
    /// numbers past this mark instead of reusing the abandoned number, so a version always names
    /// one schema and a plan cached against it cannot be served for a different one.
    version_high_water: HashMap<u64, u32>,
}

impl Catalog {
    /// The key the name of index `def` is held under: its table's schema and its name. A table that
    /// is not there (which no caller passes) counts as the default schema's.
    fn index_name_key(&self, def: &IndexDef) -> (String, String) {
        let schema = self.tables.get(&def.table.0).map_or_else(
            || nusadb_core::PUBLIC_SCHEMA.to_owned(),
            |t| t.schema.schema.clone(),
        );
        (schema, def.name.clone())
    }

    /// Release the name index `id` holds, wherever it is held.
    fn forget_index_name(&mut self, id: u64) {
        self.idx_by_name.retain(|_, held| *held != id);
    }

    /// Whether `table`'s operations should be persisted (WAL + checkpoint). An unknown/absent id is
    /// treated as durable — the safe default (a persistent table is never silently dropped).
    fn table_is_durable(&self, table: u64) -> bool {
        !self.nondurable_tables.contains(&table)
    }

    /// Whether `index`'s operations should be persisted — follows the durability of its table.
    fn index_is_durable(&self, index: u64) -> bool {
        self.indexes
            .get(&index)
            .is_none_or(|i| self.table_is_durable(i.def.table.0))
    }

    /// Whether namespace `id`'s catalog operations should be persisted.
    fn ns_is_durable(&self, id: u64) -> bool {
        !self.nondurable_namespaces.contains(&id)
    }
}

/// The transaction + lock manager (rank 6). Every critical section over it is O(1)-ish (map
/// lookups, a push) — never a tree walk.
#[derive(Debug)]
struct TxnDomain {
    txns: IdMap<u64, TxnState>,
    /// Transactions begun and not yet ended — the raw material of every read view.
    active: IdSet<u64>,
    /// While non-zero, `begin` waits: that many checkpoints are draining the active set so they
    /// can run on a quiesced engine under sustained load. Each one counts itself out, and wakes
    /// every waiter, on every exit, including failure.
    admission_paused: u32,
    next_txn_id: u64,
    /// The no-wait lock table (`LOCK TABLE` · `FOR UPDATE/SHARE` · uniqueness
    /// keys): row, key and table locks in distinct namespaces, held until the owning transaction
    /// ends. A conflict aborts (40001) immediately — never waits — so there is no deadlock to
    /// detect (the same no-wait discipline as write admission).
    locks: HashMap<LockId, LockHolders>,
    /// Transactions whose commit marker is appended but whose group `fsync` has not returned.
    /// Still in `active` too, so no view sees their writes and no writer overtakes them —
    /// but a `SERIALIZABLE` antidependency check must count them as committed: their commit
    /// record is already ordered ahead of any later committer's in the log.
    staged: HashSet<u64>,
    /// Per-table write versions, STAGED instant (SSI narrowing): bumped when a transaction
    /// that wrote the table stages its commit marker — the instant it starts counting as
    /// committed for the antidependency check. Compared at a reader's COMMIT.
    table_write_versions_staged: HashMap<u64, u64>,
    /// Per-table write versions, FINISHED instant: bumped when the transaction's writes become
    /// visible to new readers (`finish_commit`). Snapshotted at a `SERIALIZABLE` reader's
    /// BEGIN. The skip fires only when `staged_now == finished_at_begin` — a writer anywhere in
    /// the staged-but-unfinished window (whose writes the reader cannot see but whose commit
    /// already outranks the reader's) makes the two differ, forcing full validation.
    /// Without this, a single stage-time map let a reader that began during a writer's fsync
    /// inherit the bump into its baseline while not seeing the rows, hiding a write-skew abort.
    table_write_versions_finished: HashMap<u64, u64>,
    /// Prepared transactions by global identifier. Each is still in `active` and `txns` (its
    /// writes stay invisible, its locks held, its view pinned against purge) but belongs to no
    /// session. A `SERIALIZABLE` antidependency check counts it as committed, like a staged one.
    prepared_gids: HashMap<String, u64>,
    /// The order prepared transactions were prepared in, so listings and images keep it.
    next_prepare_seq: u64,
}

impl TxnDomain {
    /// Whether a table `state` read (in full or through an index) has been dropped since by a
    /// transaction that committed or staged its commit. A table is looked up when it is read, so
    /// one now missing from `cat` was created by this transaction (and dropped again, or rolled
    /// back to a savepoint), dropped by it, or dropped after the read by a transaction its snapshot
    /// cannot see. `TRUNCATE` drops its table and creates a new one, so such a drop removed every
    /// row the read saw without leaving a stamp on any of them, and the per-table write versions
    /// do not move for it either. A drop still in flight is in its transaction's
    /// `dropped_tables`; a rolled-back one put the table back.
    fn read_table_dropped(&self, cat: &Catalog, txn: u64, state: &TxnState) -> bool {
        state
            .predicate_reads
            .iter()
            .chain(state.index_reads.keys())
            .filter(|table| {
                !cat.tables.contains_key(table)
                    && !state.created_tables.contains(table)
                    && !state.dropped_tables.contains_key(table)
            })
            .any(|table| {
                match self
                    .txns
                    .iter()
                    .find(|&(&id, other)| id != txn && other.dropped_tables.contains_key(table))
                {
                    Some((id, _)) => self.staged.contains(id),
                    None => true,
                }
            })
    }
}

impl UndoOp {
    /// The table whose ROW STATE this op mutated (a stamp the antidependency check can see), or
    /// `None` for catalog/index-entry ops — an index-entry move always rides a row op on the
    /// same table, and pure DDL leaves no row stamps to conflict on.
    const fn row_table(&self) -> Option<u64> {
        match self {
            Self::Inserted { table, .. }
            | Self::Updated { table, .. }
            | Self::Deleted { table, .. } => Some(*table),
            _ => None,
        }
    }
}

impl TxnDomain {
    /// Transactions begun and not yet ended that a session still runs: the active set less the
    /// prepared transactions, which wait for no one and must not hold a checkpoint off.
    fn running(&self) -> usize {
        self.active.len().saturating_sub(self.prepared_gids.len())
    }

    /// The tables whose ROW state `txn` mutated (per its undo), or empty for a reader.
    fn touched_tables(&self, txn: u64) -> std::collections::HashSet<u64> {
        self.txns
            .get(&txn)
            .map(|state| state.undo.iter().filter_map(UndoOp::row_table).collect())
            .unwrap_or_default()
    }

    /// Bump the STAGED write version of every table `txn` wrote — at the instant its commit
    /// marker is appended (it starts counting as committed for the antidependency check).
    fn bump_staged_versions(&mut self, txn: u64) {
        for table in self.touched_tables(txn) {
            *self.table_write_versions_staged.entry(table).or_insert(0) += 1;
        }
    }

    /// Bump the FINISHED write version of every table `txn` wrote — at the instant its writes
    /// become visible to new readers. Must be called while `txn`'s state (and its undo) is
    /// still present.
    fn bump_finished_versions(&mut self, txn: u64) {
        for table in self.touched_tables(txn) {
            *self.table_write_versions_finished.entry(table).or_insert(0) += 1;
        }
    }
}

impl Default for TxnDomain {
    fn default() -> Self {
        Self {
            txns: IdMap::default(),
            active: IdSet::default(),
            admission_paused: 0,
            // Transaction id 0 is reserved: `mvcc::NO_XMAX` (= 0) marks a live version, so a
            // real transaction may never stamp an xmax of 0.
            next_txn_id: 1,
            locks: HashMap::new(),
            staged: HashSet::new(),
            table_write_versions_staged: HashMap::new(),
            table_write_versions_finished: HashMap::new(),
            prepared_gids: HashMap::new(),
            next_prepare_seq: 0,
        }
    }
}

/// The sequence domain (rank 7): its own latch so a `nextval` burst's fsyncs never stall row
/// writers.
#[derive(Debug, Default)]
struct SeqDomain {
    sequences: HashMap<u64, SequenceState>,
    seq_by_name: HashMap<String, u64>,
    next_sequence_id: u64,
    /// Names whose sequence a transaction has dropped, with that transaction and how many of its
    /// drops of the name are still undoable. While the transaction may still roll back, the name
    /// is not free: a rollback puts the old sequence back under it. Another transaction creating
    /// the name is refused (no-wait). An entry whose transaction has since committed is stale and
    /// is cleared the next time the name is created; an abort clears it through the undo.
    pending_drops: HashMap<String, (u64, usize)>,
}

impl SeqDomain {
    /// Point `name` at `id`, unless another sequence already owns the name.
    fn claim_name(&mut self, name: &str, id: u64) {
        self.seq_by_name.entry(name.to_owned()).or_insert(id);
    }

    /// Unmap `name`, but only while it still names `id`: a later sequence that took the name
    /// keeps it.
    fn release_name(&mut self, name: &str, id: u64) {
        if self.seq_by_name.get(name) == Some(&id) {
            self.seq_by_name.remove(name);
        }
    }
}

/// The undo arena (rank 8): superseded row versions addressed by [`RowMeta::undo`]; `None` =
/// slot freed by purge, freed indices recycled through `free`. The [`ReclaimGate`] around it
/// is the reclamation gate (see [`BtreeEngine`]'s latching docs).
#[derive(Debug, Default)]
struct UndoDomain {
    arena: Vec<Option<UndoVersion>>,
    free: Vec<u64>,
    /// Slots orphaned by an aborted `UPDATE` — the parked version its rollback disconnected
    /// from every chain — queued as `(slot, aborting txn)` for purge to free once the abort is
    /// SETTLED. Freeing eagerly at undo time would race a chain-walking reader that read the
    /// not-yet-rolled-back leaf and still needs the parked slot to reach its visible version;
    /// once no view concurrent with the aborting transaction remains, no such walk can exist.
    orphans: Vec<(u64, u64)>,
}

/// A borrowed catalog guard for the undo path: row/index undo needs only `read` (per-object
/// latches do the real exclusion), DDL undo needs `write`. The caller picks the guard by
/// inspecting the ops ([`BtreeEngine::undo_needs_catalog_write`]), so `get_mut` failing is a
/// logic error surfaced loudly, never a panic.
enum CatalogRef<'a> {
    Read(&'a Catalog),
    Write(&'a mut Catalog),
}

impl CatalogRef<'_> {
    const fn get(&self) -> &Catalog {
        match self {
            Self::Read(c) => c,
            Self::Write(c) => c,
        }
    }

    fn get_mut(&mut self) -> Result<&mut Catalog> {
        match self {
            Self::Write(c) => Ok(c),
            Self::Read(_) => Err(Error::Io(std::io::Error::other(
                "nusadb-btree: DDL undo reached under a catalog read guard (internal bug)",
            ))),
        }
    }
}

/// Identity of one lockable item. The variants are distinct namespaces, so a table lock, a row
/// lock and a uniqueness-key lock on the same table never alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LockId {
    /// A specific row (`SELECT ... FOR UPDATE/SHARE`).
    Row { table: u64, page: u64, slot: u16 },
    /// A logical unique-key value — serializes concurrent `UNIQUE`/`PRIMARY KEY` writers of the
    /// same key so a snapshot-based uniqueness scan cannot admit two duplicates.
    Key { table: u64, hash: u64 },
    /// The whole table (`LOCK TABLE`). Shared acquisition doubles as the intention lock
    /// under row/key locks and row writes, so `ACCESS EXCLUSIVE` sees all concurrent activity.
    Table { table: u64 },
}

/// Which transactions hold one lock: holder id → whether the hold is exclusive. Shared holders
/// coexist; an exclusive holder is alone.
#[derive(Debug, Default)]
struct LockHolders {
    holders: IdMap<u64, bool>,
}

#[derive(Debug)]
struct TableState {
    schema: TableSchema,
    /// The current root page (rank-free: an atomic, not a latch). It moves only when the root
    /// splits, and an old root stays a valid B-link entry point (its right links cover every
    /// key at or beyond its high key), so a reader loading a just-stale root still lands on the
    /// right leaf — readers enter the tree without any latch.
    root: AtomicU64,
    /// `O(1)` approximate live-row count for plan-time routing (see
    /// [`StorageEngine::approx_row_count`](nusadb_core::StorageEngine::approx_row_count)). Starts
    /// [`UNINIT`](TableState::APPROX_UNINIT); the first read fills it from an `O(n)` [`row_count`]
    /// walk (post-restart the in-memory counter is 0 but the tree may hold rows), and each commit
    /// then maintains it by the transaction's net `inserted − deleted`. A routing hint only, never a
    /// correctness input, so a slightly stale value is fine.
    approx_rows: AtomicU64,
    /// Absolute write churn since this table's stats were last refreshed by `ANALYZE`: the count of
    /// row operations (`inserts + updates + deletes`) each commit applies, reset to `0` when
    /// [`analyze_table`](StorageEngine::analyze_table) stores fresh stats. Unlike
    /// [`approx_rows`](TableState::approx_rows) this is *absolute*, not net, a table churned
    /// heavily but kept the same size still needs re-analysing, so an update and an insert+delete
    /// both count. Consumed by auto-analyze to decide when the planner's histogram/MCV statistics
    /// have gone stale. A hint only: a slightly stale value never affects correctness.
    churn_since_analyze: AtomicU64,
    /// Counts row changes: every row mutation but purge's own bumps it after the change (see
    /// [`write_rows`](TableState::write_rows)).
    purge_gen: AtomicU64,
    /// The [`purge_gen`](TableState::purge_gen) at the start of the last purge sweep that read
    /// every row and left nothing for a later pass. While the two are equal the rows hold nothing
    /// to purge and a pass skips reading them. Starts at `u64::MAX`, so the first pass sweeps.
    purge_clean_gen: AtomicU64,
    /// Rank 3 — the per-table writer latch: tree mutations, row-id minting, and the WAL append
    /// of each row op run under it, so same-table writes (and their log records) are totally
    /// ordered while different tables proceed in parallel.
    write: Mutex<TableWrite>,
    /// The current schema version — bumped by every `ALTER TABLE`.
    schema_version: u32,
    /// Every schema version this table has had, so a row written under an older one stays
    /// resolvable (the SQL layer eagerly rewrites rows on ALTER, so in practice only the current
    /// version carries live rows; the history still backs `schema_for_version`).
    schema_history: HashMap<u32, TableSchema>,
}

impl TableState {
    /// [`approx_rows`](TableState::approx_rows) sentinel: not yet initialized (no row-count walk has
    /// run). `u64::MAX` is unreachable as a real live-row count, so it is an unambiguous marker.
    const APPROX_UNINIT: u64 = u64::MAX;

    /// Take the writer latch to change rows. Releasing it records the change for purge (see
    /// [`purge_gen`](TableState::purge_gen)), so every row mutation takes the latch through here.
    /// Only purge, whose changes leave nothing more to purge, and readers of `next_row_id`, which
    /// change no row, take [`write`](TableState::write) directly.
    fn write_rows(&self) -> Result<RowWrite<'_>> {
        Ok(RowWrite {
            guard: self.write.lock().map_err(|_| poisoned())?,
            purge_gen: &self.purge_gen,
        })
    }

    /// Record a row change made without the latch (log replay owns the catalog exclusively).
    fn rows_changed(&self) {
        self.purge_gen.fetch_add(1, Ordering::Release);
    }

    /// The tree's current root as a [`nusadb_core::PageId`].
    fn root_id(&self) -> nusadb_core::PageId {
        nusadb_core::PageId(self.root.load(Ordering::Acquire))
    }

    /// Publish a (possibly moved) root after a tree mutation.
    fn set_root(&self, root: nusadb_core::PageId) {
        self.root.store(root.0, Ordering::Release);
    }

    /// The raw approximate-count word, or [`APPROX_UNINIT`](Self::APPROX_UNINIT) if never filled.
    /// Relaxed: an approximate routing hint needs no ordering.
    fn approx_rows_raw(&self) -> u64 {
        self.approx_rows.load(Ordering::Relaxed)
    }

    /// Fill the counter with `counted` (an `O(n)` walk's result) **only if still uninitialized** — so
    /// a delta that a commit applied between the walk and here is never clobbered by the stale count.
    /// A concurrent initializer computes the same count, so the loser's CAS simply no-ops.
    fn init_approx_rows(&self, counted: u64) {
        let _ = self.approx_rows.compare_exchange(
            Self::APPROX_UNINIT,
            counted,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// Apply a committed transaction's net row change (`inserted − deleted`) to the approximate
    /// count — but only once it has been initialized (an uninitialized counter stays `UNINIT` so the
    /// first read still does a full walk that already reflects every committed write). Saturating, so
    /// the estimate never wraps past `0` if concurrent deltas race.
    fn add_approx_delta(&self, delta: i64) {
        if delta == 0 {
            return;
        }
        let _ = self
            .approx_rows
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current != Self::APPROX_UNINIT).then(|| current.saturating_add_signed(delta))
            });
    }

    /// The write churn accumulated since the last `ANALYZE`. Relaxed: a staleness hint needs no
    /// ordering.
    fn churn_raw(&self) -> u64 {
        self.churn_since_analyze.load(Ordering::Relaxed)
    }

    /// Add a committed transaction's absolute row-operation count to the churn tally. Saturating, so
    /// a pathological counter never wraps.
    fn add_churn(&self, ops: u64) {
        if ops == 0 {
            return;
        }
        self.churn_since_analyze.fetch_add(ops, Ordering::Relaxed);
    }

    /// Reset the churn tally — the statistics are now fresh (called when `ANALYZE` stores them).
    fn reset_churn(&self) {
        self.churn_since_analyze.store(0, Ordering::Relaxed);
    }
}

/// The mutable per-table write state guarded by [`TableState::write`].
#[derive(Debug, Default)]
struct TableWrite {
    next_row_id: u64,
}

/// A catalog entry naming a table that no longer exists (see
/// [`BtreeEngine::repair_orphaned_catalog`]).
#[derive(Debug)]
enum Orphan {
    /// A foreign key, `CHECK`, `PRIMARY KEY` or `UNIQUE` constraint, by the table it is filed
    /// under; `what` names its kind for the log.
    Constraint {
        table: u64,
        name: String,
        what: &'static str,
    },
    /// An index of a dropped table that no constraint owns.
    Index { index: u64, name: String },
}

impl Orphan {
    fn name(&self) -> &str {
        match self {
            Self::Constraint { name, .. } | Self::Index { name, .. } => name,
        }
    }
}

/// The writer latch held for a row mutation ([`TableState::write_rows`]): dropping it bumps the
/// table's purge generation while still latched, after whatever the holder changed.
struct RowWrite<'a> {
    guard: MutexGuard<'a, TableWrite>,
    purge_gen: &'a AtomicU64,
}

impl std::ops::Deref for RowWrite<'_> {
    type Target = TableWrite;

    fn deref(&self) -> &TableWrite {
        &self.guard
    }
}

impl std::ops::DerefMut for RowWrite<'_> {
    fn deref_mut(&mut self) -> &mut TableWrite {
        &mut self.guard
    }
}

impl Drop for RowWrite<'_> {
    fn drop(&mut self) {
        self.purge_gen.fetch_add(1, Ordering::Release);
    }
}

/// A dropped table's tree, or a dropped index's two trees, queued for purge: pages are only
/// reclaimed once the dropping transaction is settled (committed and visible to every view).
#[derive(Debug)]
struct DroppedPages {
    txn: u64,
    /// The table's clustered tree, or the index's entries tree.
    root: nusadb_core::PageId,
    /// For an index, its row-to-key map; `None` for a table.
    alive_root: Option<nusadb_core::PageId>,
}

/// What a purge pass judges settlement by, taken at one instant by `purge_snapshot`.
#[derive(Debug)]
struct PurgeSnapshot {
    pinned: Vec<ReadView>,
    active: IdSet<u64>,
    /// The next transaction id at the snapshot: any stamp at or past it began afterwards.
    horizon: u64,
}

/// Overflow chain pages a row no longer references, queued for purge: reclaimed once `txn` (the
/// transaction whose update, delete or rollback retired them) is settled.
#[derive(Debug)]
struct RetiredPages {
    txn: u64,
    pages: Vec<nusadb_core::PageId>,
}

/// A sequence: its definition and the last value handed out (`None` before the first
/// `nextval`).
#[derive(Debug, Clone)]
struct SequenceState {
    def: SequenceDef,
    current: Option<i64>,
    /// The value the latest logged counter record of the sequence holds, when it is ahead of
    /// `current`: `nextval` hands out the values up to it from memory, and recovery resumes after
    /// it. `None` when the logged record holds `current` itself.
    reserved: Option<i64>,
}

/// How many values one logged counter record covers: `nextval` logs (and syncs) once for this
/// many values, and a crash skips at most this many minus one.
const SEQUENCE_RESERVE: i64 = 32;

/// The last value of the block `nextval` reserves from `next` on: `SEQUENCE_RESERVE` steps of the
/// increment, not past the bound the sequence runs to. A cycling sequence reserves nothing: once
/// it wraps around, a logged block end could not tell recovery which round it belongs to.
fn reserve_end(def: &SequenceDef, next: i64) -> i64 {
    if def.cycle {
        return next;
    }
    let span = def.increment.saturating_mul(SEQUENCE_RESERVE - 1);
    if def.increment >= 0 {
        next.saturating_add(span).min(def.max_value).max(next)
    } else {
        next.saturating_add(span).max(def.min_value).min(next)
    }
}

/// Advance `seq` one step — `start` first, then `current + increment`, wrapping to the opposite
/// bound when cycling, erring when exhausted (the sequence contract carried over unchanged from the predecessor engine).
fn advance_sequence(seq: &mut SequenceState) -> Result<i64> {
    let d = &seq.def;
    let next = match seq.current {
        None => d.start,
        Some(cur) => match cur.checked_add(d.increment) {
            Some(v) if d.increment >= 0 && v <= d.max_value => v,
            Some(v) if d.increment < 0 && v >= d.min_value => v,
            _ if d.cycle => {
                if d.increment >= 0 {
                    d.min_value
                } else {
                    d.max_value
                }
            },
            _ => return Err(sequence_error("sequence reached its limit")),
        },
    };
    seq.current = Some(next);
    Ok(next)
}

fn sequence_error(msg: &str) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        msg.to_owned(),
    ))
}

fn sequence_not_found(id: SequenceId) -> Error {
    sequence_error(&format!("sequence {} not found", id.0))
}

/// Apply one `ALTER TABLE` action to `schema` in place (validation rules carried over unchanged from the predecessor engine).
fn apply_alter(schema: &mut TableSchema, op: &AlterOp) -> Result<()> {
    match op {
        AlterOp::AddColumn(col) => {
            if schema.columns.iter().any(|c| c.name == col.name) {
                return Err(alter_error(&format!("column {} already exists", col.name)));
            }
            schema.columns.push(col.clone());
        },
        AlterOp::DropColumn { name } => {
            let before = schema.columns.len();
            schema.columns.retain(|c| &c.name != name);
            if schema.columns.len() == before {
                return Err(alter_error(&format!("column {name} not found")));
            }
        },
        AlterOp::RenameColumn { from, to } => {
            if from != to && schema.columns.iter().any(|c| &c.name == to) {
                return Err(alter_error(&format!("column {to} already exists")));
            }
            let col = schema
                .columns
                .iter_mut()
                .find(|c| &c.name == from)
                .ok_or_else(|| alter_error(&format!("column {from} not found")))?;
            col.name.clone_from(to);
        },
        AlterOp::RenameTable { name } => {
            schema.name.clone_from(name);
        },
        AlterOp::AlterColumnType { column, ty } => {
            let col = schema
                .columns
                .iter_mut()
                .find(|c| &c.name == column)
                .ok_or_else(|| alter_error(&format!("column {column} not found")))?;
            col.ty = *ty;
        },
        AlterOp::SetNotNull { column } | AlterOp::DropNotNull { column } => {
            let col = schema
                .columns
                .iter_mut()
                .find(|c| &c.name == column)
                .ok_or_else(|| alter_error(&format!("column {column} not found")))?;
            col.nullable = matches!(op, AlterOp::DropNotNull { .. });
        },
    }
    Ok(())
}

fn alter_error(msg: &str) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("nusadb-btree: {msg}"),
    ))
}

fn schema_error(msg: &str) -> Error {
    // Same shape as `alter_error` (both are InvalidInput DDL errors) — kept as a distinct name
    // for call-site readability.
    alter_error(msg)
}

fn schema_not_found(id: SchemaId) -> Error {
    schema_error(&format!("schema id {} not found", id.0))
}

/// A declared `PRIMARY KEY` / `UNIQUE` constraint: the catalog record beside its backing index.
#[derive(Debug, Clone)]
struct UniqueState {
    name: String,
    columns: Vec<String>,
    primary: bool,
    index: u64,
    /// `UNIQUE ... NULLS NOT DISTINCT` — `NULL` key values are treated as equal (at most one NULL row).
    nulls_not_distinct: bool,
}

/// A declared `CHECK` constraint: name + the SQL layer's opaque predicate bytes.
#[derive(Debug, Clone)]
struct CheckState {
    name: String,
    expr: Vec<u8>,
}

/// A declared `FOREIGN KEY`: child/parent linkage plus the two backing indexes.
#[derive(Debug, Clone)]
struct FkState {
    name: String,
    child_table: u64,
    child_columns: Vec<String>,
    parent_table: u64,
    /// The parent's PK/UNIQUE backing index the FK resolves referenced keys against.
    parent_index: u64,
    /// The child-side (non-unique) index the SQL layer maintains on child writes.
    child_index: u64,
    on_delete: FkAction,
    on_update: FkAction,
}

/// A secondary index: the catalog definition plus its sorted entries. The map is ordered
/// by the opaque key bytes, so a range scan walks it in ascending key order; each key maps to
/// the row-ids carrying it (non-unique indexes may hold several). Each entry carries its own
/// MVCC stamps (`xmin`/`xmax`): the SQL layer never deletes an entry when an `UPDATE` moves a
/// row to a new key (it only inserts the new one), and the row keeps its address across
/// versions, so the base row alone cannot tell a reader which KEY its visible version carries —
/// the entry stamps do. `index_insert` under a new key dead-stamps the row's previous alive
/// entry in the same index (one alive key per row per index), and `index_scan` filters entries
/// by the caller's view before resolving the base row (2-hop, ADR 008 §D2).
#[derive(Debug)]
struct IndexState {
    def: IndexDef,
    /// Whether every live row has its entry (the coverage promise). True from birth: the
    /// creating statement backfills in the same transaction, and every later write maintains
    /// the entries. Never flips after creation, so it lives outside the data latch.
    complete: bool,
    /// Rank 4 — the per-index latch: scans hold `read`, and every entry mutation (including its
    /// uniqueness pre-check and WAL append, which must be atomic with the apply) holds `write`.
    data: Arc<RwLock<IndexData>>,
}

/// One index's entries, guarded by [`IndexState::data`]. The entries live in pages: a
/// [`KeyTree`] ordered by `(key, row)` whose value is the entry's visibility ranges, and a second
/// one keyed by the row id alone mapping each row to its one alive key (the reverse map
/// `index_insert` consults to stamp a row's previous key). Both are only read or changed under
/// the index latch, so they need no latch of their own and pages they drop are freed at once. An
/// entry too large for an index page (a very long key, or a row whose key moved back and forth
/// under long-lived snapshots) is kept in memory in `big` instead; every read looks in both,
/// merged in order.
#[derive(Debug)]
struct IndexData {
    root: nusadb_core::PageId,
    alive_root: nusadb_core::PageId,
    big: BTreeMap<Vec<u8>, BTreeMap<u64, Vec<EntryMeta>>>,
    /// Rows whose alive key is too long for the row-to-key map's pages.
    alive_big: IdMap<u64, Vec<u8>>,
    /// Every `(key, row)` holding a dead-stamped range: what purge visits for settled stamps,
    /// instead of walking the index.
    dead: HashMap<Vec<u8>, HashSet<u64>>,
    /// Resident bytes of what this index keeps in memory (`big`, `alive_big` and `dead`),
    /// maintained on each change so [`BtreeEngine::resident_bytes`] can fold it into the global
    /// ceiling without a walk. The entries in pages are the page cache's to bound.
    bytes: u64,
}

/// Estimated resident bytes an in-memory entry or dead-set slot retains beyond its key: map and
/// hash nodes, vector headers, the stamps. A deliberate over-estimate; it only has to be
/// maintained symmetrically so the counter never drifts.
const PER_INDEX_ENTRY_BYTES: u64 = 128;

const fn index_entry_bytes(key_len: usize) -> u64 {
    key_len as u64 * 2 + PER_INDEX_ENTRY_BYTES
}

/// Free every page of `state`'s trees: for an index no reader can reach any more.
fn free_index_pages(store: &PagedStore, state: &IndexState) -> Result<()> {
    let pages = state.data.read().map_err(|_| poisoned())?.pages(store)?;
    for page in pages {
        store.deallocate_page(page)?;
    }
    Ok(())
}

/// A visitor of index entries: `(key, row, ranges)`, returning whether to go on.
type EntryVisit<'a> = dyn FnMut(&[u8], u64, &[EntryMeta]) -> Result<bool> + 'a;

/// One visibility range of an index entry: the transaction that created it and (if dead-stamped)
/// the one that superseded it — `mvcc::NO_XMAX` while alive. A `(key, row)` slot holds a small
/// vec of these (almost always one): a row whose key moves away and later moves **back** earns a
/// second disjoint range, so a snapshot pinned before the first move and one taken after the
/// second each find the range their version of the row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryMeta {
    xmin: u64,
    xmax: u64,
}

/// The ranges of one entry as stored in an index page: 16 bytes each, `xmin` then `xmax`.
fn encode_metas(metas: &[EntryMeta]) -> Vec<u8> {
    let mut out = Vec::with_capacity(metas.len() * 16);
    for m in metas {
        out.extend_from_slice(&m.xmin.to_le_bytes());
        out.extend_from_slice(&m.xmax.to_le_bytes());
    }
    out
}

fn decode_metas(bytes: &[u8]) -> Vec<EntryMeta> {
    bytes
        .chunks_exact(16)
        .filter_map(|c| {
            let xmin = u64::from_le_bytes(c.get(..8)?.try_into().ok()?);
            let xmax = u64::from_le_bytes(c.get(8..)?.try_into().ok()?);
            Some(EntryMeta { xmin, xmax })
        })
        .collect()
}

/// What one [`IndexData::apply_insert`] actually did, recorded by the caller so the inverse is
/// exact.
enum AppliedInsert {
    /// The row's alive entry already carries this key (a same-key `UPDATE` re-insert: the old and
    /// new row versions share the key, and the existing entry — whose `xmin` every reader of
    /// either version already sees — serves both). Nothing changed; nothing to undo
    /// (overwriting the committed entry here, as the first
    /// draft did, loses its `xmin` for concurrent readers and its identity for rollback).
    Noop,
    /// A new alive range was pushed; `stamped` is the old key whose alive range was dead-stamped
    /// (a key move), if any.
    Inserted { stamped: Option<Vec<u8>> },
}

impl IndexData {
    /// A new, empty index: an empty entries tree and an empty row-to-key map.
    fn create(store: &PagedStore) -> Result<Self> {
        let root = KeyTree::create(store)?.root();
        let alive_root = KeyTree::create(store)?.root();
        Ok(Self::open(root, alive_root))
    }

    /// The index whose trees are rooted at `root` and `alive_root`.
    fn open(root: nusadb_core::PageId, alive_root: nusadb_core::PageId) -> Self {
        Self {
            root,
            alive_root,
            big: BTreeMap::new(),
            alive_big: IdMap::default(),
            dead: HashMap::new(),
            bytes: 0,
        }
    }

    /// Every page the index's trees hold.
    fn pages(&self, store: &PagedStore) -> Result<Vec<nusadb_core::PageId>> {
        let mut pages = KeyTree::open(store, self.root).pages()?;
        pages.extend(KeyTree::open(store, self.alive_root).pages()?);
        Ok(pages)
    }

    /// Whether the entry with ranges `metas` is visible under `view`: any range visible.
    fn entry_visible(metas: &[EntryMeta], view: &ReadView) -> bool {
        metas
            .iter()
            .any(|m| view.sees(m.xmin) && (m.xmax == mvcc::NO_XMAX || !view.sees(m.xmax)))
    }

    /// The ranges under `(key, row)`, if the entry exists.
    fn load(&self, store: &PagedStore, key: &[u8], row: u64) -> Result<Option<Vec<EntryMeta>>> {
        if let Some(metas) = self.big.get(key).and_then(|rows| rows.get(&row)) {
            return Ok(Some(metas.clone()));
        }
        Ok(KeyTree::open(store, self.root)
            .get(key, row)?
            .map(|v| decode_metas(&v)))
    }

    /// Store `metas` under `(key, row)`: in the pages when the entry fits one, in memory when not,
    /// and nowhere when empty. Keeps the dead set and the byte count in step.
    fn save(
        &mut self,
        store: &PagedStore,
        key: &[u8],
        row: u64,
        metas: &[EntryMeta],
    ) -> Result<()> {
        let was_big = self.big_remove(key, row);
        let mut tree = KeyTree::open(store, self.root);
        if metas.is_empty() {
            if !was_big {
                tree.delete(key, row)?;
            }
        } else {
            let value = encode_metas(metas);
            if keytree::fits(key.len(), value.len()) {
                tree.put(key, row, &value)?;
            } else {
                if !was_big {
                    tree.delete(key, row)?;
                }
                self.bytes = self
                    .bytes
                    .saturating_add(index_entry_bytes(key.len()) + 16 * metas.len() as u64);
                self.big
                    .entry(key.to_vec())
                    .or_default()
                    .insert(row, metas.to_vec());
            }
        }
        self.root = tree.root();
        if metas.iter().any(|m| m.xmax != mvcc::NO_XMAX) {
            if self.dead.entry(key.to_vec()).or_default().insert(row) {
                self.bytes = self.bytes.saturating_add(index_entry_bytes(key.len()));
            }
        } else if let Some(rows) = self.dead.get_mut(key)
            && rows.remove(&row)
        {
            if rows.is_empty() {
                self.dead.remove(key);
            }
            self.bytes = self.bytes.saturating_sub(index_entry_bytes(key.len()));
        }
        Ok(())
    }

    /// Drop `(key, row)` from the in-memory entries; whether it was there.
    fn big_remove(&mut self, key: &[u8], row: u64) -> bool {
        let Some(rows) = self.big.get_mut(key) else {
            return false;
        };
        let Some(metas) = rows.remove(&row) else {
            return false;
        };
        if rows.is_empty() {
            self.big.remove(key);
        }
        self.bytes = self
            .bytes
            .saturating_sub(index_entry_bytes(key.len()) + 16 * metas.len() as u64);
        true
    }

    /// The row's alive key, from the row-to-key map.
    fn alive_key(&self, store: &PagedStore, row: u64) -> Result<Option<Vec<u8>>> {
        if let Some(key) = self.alive_big.get(&row) {
            return Ok(Some(key.clone()));
        }
        KeyTree::open(store, self.alive_root).get(&row.to_be_bytes(), 0)
    }

    /// Point the row-to-key map at `key` for `row`.
    fn set_alive(&mut self, store: &PagedStore, row: u64, key: &[u8]) -> Result<()> {
        let mut map = KeyTree::open(store, self.alive_root);
        if keytree::fits(8, key.len()) {
            map.put(&row.to_be_bytes(), 0, key)?;
            if let Some(old) = self.alive_big.remove(&row) {
                self.bytes = self.bytes.saturating_sub(index_entry_bytes(old.len()));
            }
        } else {
            map.delete(&row.to_be_bytes(), 0)?;
            self.bytes = self.bytes.saturating_add(index_entry_bytes(key.len()));
            if let Some(old) = self.alive_big.insert(row, key.to_vec()) {
                self.bytes = self.bytes.saturating_sub(index_entry_bytes(old.len()));
            }
        }
        self.alive_root = map.root();
        Ok(())
    }

    /// Drop `row` from the row-to-key map.
    fn clear_alive(&mut self, store: &PagedStore, row: u64) -> Result<()> {
        if let Some(old) = self.alive_big.remove(&row) {
            self.bytes = self.bytes.saturating_sub(index_entry_bytes(old.len()));
        }
        let mut map = KeyTree::open(store, self.alive_root);
        map.delete(&row.to_be_bytes(), 0)?;
        self.alive_root = map.root();
        Ok(())
    }

    /// Call `f(key, row, ranges)` for every entry whose key lies within `lo..hi`, ordered by
    /// `(key, row)` (descending when `backward`), until it returns `false`: the pages and the
    /// in-memory entries merged.
    fn scan<F>(
        &self,
        store: &PagedStore,
        lo: Bound<&[u8]>,
        hi: Bound<&[u8]>,
        backward: bool,
        mut f: F,
    ) -> Result<()>
    where
        F: FnMut(&[u8], u64, &[EntryMeta]) -> Result<bool>,
    {
        let mut big: Vec<(&[u8], u64, &[EntryMeta])> = if self.big.is_empty() {
            Vec::new()
        } else {
            self.big
                .range::<[u8], _>((lo, hi))
                .flat_map(|(k, rows)| {
                    rows.iter()
                        .map(move |(r, m)| (k.as_slice(), *r, m.as_slice()))
                })
                .collect()
        };
        if backward {
            big.reverse();
        }
        let before = |a: (&[u8], u64), b: (&[u8], u64)| if backward { a > b } else { a < b };
        let mut next_big = 0;
        let mut stopped = false;
        KeyTree::open(store, self.root).scan(lo, hi, backward, |key, row, value| {
            while let Some(&(bk, br, bm)) = big.get(next_big) {
                if !before((bk, br), (key, row)) {
                    break;
                }
                next_big += 1;
                if !f(bk, br, bm)? {
                    stopped = true;
                    return Ok(false);
                }
            }
            if f(key, row, &decode_metas(value))? {
                Ok(true)
            } else {
                stopped = true;
                Ok(false)
            }
        })?;
        if !stopped {
            for &(bk, br, bm) in big.get(next_big..).unwrap_or_default() {
                if !f(bk, br, bm)? {
                    break;
                }
            }
        }
        Ok(())
    }

    /// [`scan`](Self::scan) forward from just past the entry `(key, row)` = `after` to `hi`: the
    /// pages are entered at that position rather than at the start of its key, so a range resumed
    /// inside one key's many rows never re-reads the rows before it.
    fn scan_after<F>(
        &self,
        store: &PagedStore,
        after: (&[u8], u64),
        hi: Bound<&[u8]>,
        mut f: F,
    ) -> Result<()>
    where
        F: FnMut(&[u8], u64, &[EntryMeta]) -> Result<bool>,
    {
        // The in-memory entries past `after`, merged lazily so a resumed batch reads only what
        // it reaches.
        let mut big = self
            .big
            .range::<[u8], _>((Bound::Included(after.0), hi))
            .flat_map(|(k, rows)| {
                rows.iter()
                    .map(move |(r, m)| (k.as_slice(), *r, m.as_slice()))
            })
            .filter(|&(k, r, _)| (k, r) > after)
            .peekable();
        let mut stopped = false;
        KeyTree::open(store, self.root).scan_after(after, hi, |key, row, value| {
            while let Some(&(bk, br, bm)) = big.peek() {
                if (bk, br) >= (key, row) {
                    break;
                }
                big.next();
                if !f(bk, br, bm)? {
                    stopped = true;
                    return Ok(false);
                }
            }
            if f(key, row, &decode_metas(value))? {
                Ok(true)
            } else {
                stopped = true;
                Ok(false)
            }
        })?;
        if !stopped {
            for (bk, br, bm) in big {
                if !f(bk, br, bm)? {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Call `visit(key, row, ranges)` for the entries whose key lies within `lo..hi`, keys
    /// ascending (descending when `backward`) and, in both directions, the rows under one key
    /// ascending, until it returns `false`.
    fn walk_rows(
        &self,
        store: &PagedStore,
        lo: Bound<&[u8]>,
        hi: Bound<&[u8]>,
        backward: bool,
        visit: &mut EntryVisit<'_>,
    ) -> Result<()> {
        if !backward {
            return self.scan(store, lo, hi, false, |key, row, metas| {
                visit(key, row, metas)
            });
        }
        // Backward, one key at a time: find the next key below the last one, then visit its rows
        // in a forward walk of just that key, so no key's rows are ever buffered.
        let mut upper: Option<Vec<u8>> = None;
        loop {
            let hi_now = upper.as_deref().map_or(hi, Bound::Excluded);
            let mut next_key: Option<Vec<u8>> = None;
            self.scan(store, lo, hi_now, true, |key, _, _| {
                next_key = Some(key.to_vec());
                Ok(false)
            })?;
            let Some(key) = next_key else {
                return Ok(());
            };
            let mut stopped = false;
            self.scan(
                store,
                Bound::Included(&key),
                Bound::Included(&key),
                false,
                |_, row, metas| {
                    if visit(&key, row, metas)? {
                        Ok(true)
                    } else {
                        stopped = true;
                        Ok(false)
                    }
                },
            )?;
            if stopped {
                return Ok(());
            }
            upper = Some(key);
        }
    }

    /// Every `(key, row)` of the dead set.
    fn dead_pairs(&self) -> Vec<(Vec<u8>, u64)> {
        self.dead
            .iter()
            .flat_map(|(key, rows)| rows.iter().map(move |&row| (key.clone(), row)))
            .collect()
    }

    /// The rows under exactly `key`, with their ranges.
    fn rows_for(&self, store: &PagedStore, key: &[u8]) -> Result<Vec<(u64, Vec<EntryMeta>)>> {
        let mut out = Vec::new();
        self.scan(
            store,
            Bound::Included(key),
            Bound::Included(key),
            false,
            |_, row, metas| {
                out.push((row, metas.to_vec()));
                Ok(true)
            },
        )?;
        Ok(out)
    }

    /// Apply one entry insert by `txn`. A same-key re-insert over the row's alive entry is a
    /// no-op; a key move dead-stamps the old key's alive range and pushes a fresh range under the
    /// new key (appending, never overwriting, so a re-used key keeps its older ranges for pinned
    /// snapshots). Shared by the live path and WAL replay, so recovery re-derives the same state.
    fn apply_insert(
        &mut self,
        store: &PagedStore,
        key: &[u8],
        row_id: u64,
        txn: u64,
    ) -> Result<AppliedInsert> {
        let stamped = match self.alive_key(store, row_id)? {
            Some(old_key) if old_key.as_slice() == key => return Ok(AppliedInsert::Noop),
            Some(old_key) => {
                if let Some(mut metas) = self.load(store, &old_key, row_id)? {
                    if let Some(meta) = metas.iter_mut().rfind(|m| m.xmax == mvcc::NO_XMAX) {
                        meta.xmax = txn;
                    }
                    self.save(store, &old_key, row_id, &metas)?;
                }
                Some(old_key)
            },
            None => None,
        };
        let mut metas = self.load(store, key, row_id)?.unwrap_or_default();
        metas.push(EntryMeta {
            xmin: txn,
            xmax: mvcc::NO_XMAX,
        });
        self.save(store, key, row_id, &metas)?;
        self.set_alive(store, row_id, key)?;
        Ok(AppliedInsert::Inserted { stamped })
    }

    /// Remove the alive range `txn` pushed — the exact inverse of an
    /// [`AppliedInsert::Inserted`] — and clear the reverse map if it pointed here.
    fn remove_inserted(
        &mut self,
        store: &PagedStore,
        key: &[u8],
        row_id: u64,
        txn: u64,
    ) -> Result<()> {
        if let Some(mut metas) = self.load(store, key, row_id)? {
            if let Some(pos) = metas
                .iter()
                .rposition(|m| m.xmin == txn && m.xmax == mvcc::NO_XMAX)
            {
                metas.remove(pos);
            }
            self.save(store, key, row_id, &metas)?;
        }
        if self
            .alive_key(store, row_id)?
            .is_some_and(|k| k.as_slice() == key)
        {
            self.clear_alive(store, row_id)?;
        }
        Ok(())
    }

    /// Apply one physical entry removal (the raw `index_delete` treaty call): drop the row's
    /// alive range under `key`, and clear the reverse map if it pointed here. Returns the removed
    /// range's stamps, if one existed.
    fn apply_delete(
        &mut self,
        store: &PagedStore,
        key: &[u8],
        row_id: u64,
    ) -> Result<Option<EntryMeta>> {
        let Some(mut metas) = self.load(store, key, row_id)? else {
            return Ok(None);
        };
        let Some(pos) = metas.iter().rposition(|m| m.xmax == mvcc::NO_XMAX) else {
            return Ok(None);
        };
        let removed = metas.remove(pos);
        self.save(store, key, row_id, &metas)?;
        if self
            .alive_key(store, row_id)?
            .is_some_and(|k| k.as_slice() == key)
        {
            self.clear_alive(store, row_id)?;
        }
        Ok(Some(removed))
    }

    /// Apply one dead-stamp reversal: revive the range `txn` stamped (the inverse of the stamp
    /// [`apply_insert`](Self::apply_insert) placed) and point the reverse map back at it.
    fn apply_unstamp(
        &mut self,
        store: &PagedStore,
        key: &[u8],
        row_id: u64,
        txn: u64,
    ) -> Result<()> {
        let Some(mut metas) = self.load(store, key, row_id)? else {
            return Ok(());
        };
        let Some(meta) = metas.iter_mut().rfind(|m| m.xmax == txn) else {
            return Ok(());
        };
        meta.xmax = mvcc::NO_XMAX;
        self.save(store, key, row_id, &metas)?;
        self.set_alive(store, row_id, key)
    }

    /// Push a previously removed range back (the inverse of [`apply_delete`](Self::apply_delete)),
    /// used when a physical entry removal rolls back. Re-earns the reverse-map slot only for an
    /// alive range.
    fn restore_deleted(
        &mut self,
        store: &PagedStore,
        key: &[u8],
        row_id: u64,
        meta: EntryMeta,
    ) -> Result<()> {
        let mut metas = self.load(store, key, row_id)?.unwrap_or_default();
        metas.push(meta);
        self.save(store, key, row_id, &metas)?;
        if meta.xmax == mvcc::NO_XMAX {
            self.set_alive(store, row_id, key)?;
        }
        Ok(())
    }

    /// Put an alive entry the image carries outside its pages straight into the in-memory
    /// entries (the row-to-key map in the pages already names it).
    fn restore_image_entry(&mut self, key: &[u8], row_id: u64, txn: u64) {
        // A key too long for the row-to-key map's pages was held in memory there too.
        if !keytree::fits(8, key.len()) {
            self.bytes = self.bytes.saturating_add(index_entry_bytes(key.len()));
            self.alive_big.insert(row_id, key.to_vec());
        }
        let metas = self
            .big
            .entry(key.to_vec())
            .or_default()
            .entry(row_id)
            .or_default();
        metas.push(EntryMeta {
            xmin: txn,
            xmax: mvcc::NO_XMAX,
        });
        self.bytes = self.bytes.saturating_add(index_entry_bytes(key.len()) + 16);
    }

    /// Reclaim what purge may: every range of a row in `removed` (its base row is gone), and
    /// every dead-stamped range whose stamp `settled` vouches for. Visits only the dead set and
    /// the removed rows' alive entries, never the whole index. Returns the ranges removed.
    fn purge(
        &mut self,
        store: &PagedStore,
        removed: &HashSet<u64>,
        settled: &dyn Fn(u64) -> bool,
    ) -> Result<usize> {
        let mut targets: Vec<(Vec<u8>, u64)> = self.dead_pairs();
        for &row in removed {
            if let Some(key) = self.alive_key(store, row)? {
                targets.push((key, row));
            }
        }
        targets.sort_unstable();
        targets.dedup();
        let mut count = 0;
        for (key, row) in targets {
            let Some(mut metas) = self.load(store, &key, row)? else {
                continue;
            };
            let before = metas.len();
            metas.retain(|m| {
                !(removed.contains(&row) || (m.xmax != mvcc::NO_XMAX && settled(m.xmax)))
            });
            if metas.len() != before {
                count += before - metas.len();
                self.save(store, &key, row, &metas)?;
            }
        }
        for &row in removed {
            self.clear_alive(store, row)?;
        }
        Ok(count)
    }

    /// Drop every dead-stamped range. Only for a quiesced engine (a checkpoint: no transaction
    /// active, no scan open), when every stamp is settled.
    fn drop_dead_ranges(&mut self, store: &PagedStore) -> Result<()> {
        let dead = self.dead_pairs();
        for (key, row) in dead {
            if let Some(mut metas) = self.load(store, &key, row)? {
                metas.retain(|m| m.xmax == mvcc::NO_XMAX);
                self.save(store, &key, row, &metas)?;
            }
        }
        Ok(())
    }
}

/// A savepoint of a transaction: its name, and the lengths of the transaction's undo list and lock
/// list when it was taken. `ROLLBACK TO` undoes the writes past the first and releases the locks
/// past the second.
#[derive(Debug)]
struct Savepoint {
    name: String,
    undo: usize,
    locks: usize,
}

/// The index ranges a `SERIALIZABLE` commit checks, per table.
type IndexRangeChecks = Vec<(u64, Arc<HashSet<IndexRangeRead>>)>;

/// Whether the version chain of row `row_id`, stored as `stored`, holds a creation or deletion by
/// a transaction `conflicting` accepts above the version `pinned` sees: a read-write
/// antidependency on a row that was read. The walk goes from the newest version down, so an
/// in-flight write stacked on a committed one does not hide it. The caller holds the reclamation
/// gate `undo`.
fn chain_conflicts(
    undo: &UndoDomain,
    pinned: &ReadView,
    conflicting: &dyn Fn(u64) -> bool,
    row_id: u64,
    stored: &[u8],
) -> Result<bool> {
    let (mut meta, _) = mvcc::decode_row(stored).ok_or_else(|| corrupt_row(row_id))?;
    loop {
        if conflicting(meta.xmin) || (meta.xmax != mvcc::NO_XMAX && conflicting(meta.xmax)) {
            return Ok(true);
        }
        // Reached the version the snapshot sees (the one that was read): everything below is
        // what was read or older.
        if pinned.sees(meta.xmin) || meta.undo == mvcc::NO_UNDO {
            return Ok(false);
        }
        let Some(Some(prev)) = undo
            .arena
            .get(usize::try_from(meta.undo).unwrap_or(usize::MAX))
        else {
            // A purged slot is unreachable by construction; nothing older to check.
            return Ok(false);
        };
        meta = prev.meta;
    }
}

/// One key range a `SERIALIZABLE` transaction read through an index: the bounds the scan
/// covered, which for a lookup that found nothing is still the key it looked for, and for a
/// `LIMIT` scan ends at the last key it returned.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct IndexRangeRead {
    index: u64,
    lo: Bound<Vec<u8>>,
    hi: Bound<Vec<u8>>,
}

impl IndexRangeRead {
    /// What a scan of `index` over `[lo, hi]` in `direction` covered: the whole range, or, when
    /// a cap stopped it at the key `stopped_at`, the range from where it started to that key.
    fn covered(
        index: u64,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        stopped_at: Option<Vec<u8>>,
        direction: ScanDirection,
    ) -> Self {
        let (lo, hi) = match (stopped_at, direction) {
            (None, _) => (lo, hi),
            (Some(key), ScanDirection::Forward) => (lo, Bound::Included(key)),
            (Some(key), ScanDirection::Backward) => (Bound::Included(key), hi),
        };
        Self { index, lo, hi }
    }

    /// The memory the record holds, for the per-table cap.
    fn bytes(&self) -> usize {
        let len = |b: &Bound<Vec<u8>>| match b {
            Bound::Included(k) | Bound::Excluded(k) => k.len(),
            Bound::Unbounded => 0,
        };
        len(&self.lo) + len(&self.hi) + INDEX_RANGE_READ_OVERHEAD
    }
}

/// The index ranges one `SERIALIZABLE` transaction read in one table, with the memory they
/// hold. Past [`MAX_INDEX_RANGE_READS`] ranges or [`MAX_INDEX_RANGE_READ_BYTES`] bytes the table
/// is recorded as read in full instead (see `TxnState::index_reads`).
#[derive(Debug, Default)]
struct TableRangeReads {
    ranges: Arc<HashSet<IndexRangeRead>>,
    bytes: usize,
}

/// How many distinct index ranges a `SERIALIZABLE` transaction records per table before it
/// records the table as read in full. Each range costs one index descent at commit, so this
/// bounds both the memory and the commit-time check.
const MAX_INDEX_RANGE_READS: usize = 4096;

/// The memory, in bytes, the index ranges of one table may hold before the table is recorded
/// as read in full.
const MAX_INDEX_RANGE_READ_BYTES: usize = 1 << 20;

/// Estimated bytes one recorded range holds beyond its keys: the set slot, the bounds and the
/// vector headers. An over-estimate, only used against the cap.
const INDEX_RANGE_READ_OVERHEAD: usize = 96;

#[derive(Debug)]
struct TxnState {
    undo: UndoLog,
    /// Each open savepoint: its name, and how long the undo list and the lock list were when it
    /// was taken.
    savepoints: Vec<Savepoint>,
    level: IsolationLevel,
    /// The transaction's current visibility snapshot (`view_for`). Fixed at `BEGIN` for
    /// `REPEATABLE READ`/`SERIALIZABLE`; refreshed at each statement start for `READ COMMITTED`/
    /// `READ UNCOMMITTED` (`begin_statement`), so every read within one statement sees a consistent
    /// view while a later statement sees intervening commits.
    pinned: ReadView,
    /// The `(table, row_id)` rows this transaction has read through a full scan (an index scan
    /// records its key range in `index_reads` instead), tracked **only under `SERIALIZABLE`** to
    /// detect a read-write antidependency:
    /// at commit, if any row it read was modified (or deleted) by a concurrent transaction that
    /// committed after its snapshot, it aborts (40001). This turns snapshot isolation into
    /// row-level serializability — it prevents write-skew over existing rows, the anomaly the
    /// Hermitage `G2` case exercises. Rows that did not yet exist are covered by `predicate_reads`
    /// and `index_reads`. Empty for every other level: `REPEATABLE READ` is snapshot isolation,
    /// which permits write-skew by design.
    reads: IdSet<(u64, u64)>,
    /// The tables this transaction read through a **full scan** — a predicate read of the whole
    /// relation — tracked **only under `SERIALIZABLE`**. At commit, if a concurrent transaction that
    /// committed after this one's snapshot inserted a row into any of these tables, that is a
    /// read-write antidependency over a row that did not exist at scan time (a phantom): the reader
    /// aborts (40001). This extends the row-level check to new rows for a sequential scan, matching a
    /// relation-level predicate lock. The commit-time walk checks each row's whole chain for a
    /// concurrent-committed creation or deletion, so it also stands for the rows read, which is
    /// what lets an index read fall back to it (see `index_reads`). Empty for every other level
    /// (snapshot isolation permits phantoms by design).
    predicate_reads: HashSet<u64>,
    /// The key ranges this transaction read through an index, per table, tracked **only under
    /// `SERIALIZABLE`**. An index scan records the range it covered instead of the rows it
    /// returned: at commit the range is walked again, and an entry in it that a concurrent
    /// transaction committed after this one's snapshot created or dead-stamped (an insert into
    /// the range, or an update moving a key into or out of it), or a row it holds that this
    /// transaction saw and a concurrent one then changed or deleted, is a read-write
    /// antidependency (40001). Keys outside every recorded range never conflict. A table with
    /// too many ranges moves to `predicate_reads` (read in full), and a table already there
    /// records no ranges.
    index_reads: HashMap<u64, TableRangeReads>,
    /// The tables this transaction created, kept when a savepoint rollback removes one again: a
    /// table it read and is now gone from the catalog was its own, not dropped by anyone else.
    created_tables: IdSet<u64>,
    /// The tables this transaction dropped, each with the position of its undo entry, so a
    /// savepoint rollback that restores a table forgets its drop. Read by other transactions'
    /// commit-time checks to tell a drop in flight from a committed one.
    dropped_tables: IdMap<u64, usize>,
    /// Every lock this transaction holds, released when it ends (commit, rollback, or abort).
    locks: Vec<LockId>,
    /// The per-table write versions observed at `begin` — tracked **only under `SERIALIZABLE`**
    /// (empty otherwise): the antidependency check skips every read of a table whose version has
    /// not moved (SSI narrowing).
    write_versions_at_begin: HashMap<u64, u64>,
    /// Bytes of uncommitted row data this transaction has written — the running total the optional
    /// [`BtreeEngine::with_max_txn_write_bytes`] ceiling is checked against. Always maintained; only
    /// consulted when a limit is configured. Discarded when the transaction ends (commit/abort).
    write_bytes: u64,
    /// Set once `PREPARE TRANSACTION` made the transaction durable: it then belongs to no session
    /// and waits for `COMMIT PREPARED` or `ROLLBACK PREPARED` (see [`prepared`]).
    prepared: Option<Box<prepared::PreparedMeta>>,
    /// While a DDL statement reads under [`begin_fresh_reads`](StorageEngine::begin_fresh_reads):
    /// how deep the calls nest and the snapshot to put back when the outermost one ends.
    fresh_reads: Option<(u32, ReadView)>,
    /// How many times [`begin_statement`](StorageEngine::begin_statement) has run for the
    /// transaction: tells apart the table resolutions of one statement from those of an earlier
    /// one (see `uncommitted`).
    statements: u64,
}

impl TxnState {
    /// Add `range` of `table` to the index reads (nothing for a range that can hold no key). A
    /// table already read in full records nothing more; one whose ranges pass the caps is
    /// recorded as read in full instead, and its ranges are dropped.
    fn record_index_read(&mut self, table: u64, range: IndexRangeRead) {
        if self.predicate_reads.contains(&table) || index_range_is_empty(&range.lo, &range.hi) {
            return;
        }
        let reads = self.index_reads.entry(table).or_default();
        let bytes = range.bytes();
        // Copies the set only while a commit-time check holds the previous one.
        if Arc::make_mut(&mut reads.ranges).insert(range) {
            reads.bytes = reads.bytes.saturating_add(bytes);
        }
        if reads.ranges.len() > MAX_INDEX_RANGE_READS || reads.bytes > MAX_INDEX_RANGE_READ_BYTES {
            self.index_reads.remove(&table);
            self.predicate_reads.insert(table);
        }
    }

    /// The index ranges of the tables `write_moved` accepts, for the commit-time check: shared
    /// handles, not copies. A table read in full needs none of its ranges checked: the whole-table
    /// walk covers it.
    fn index_range_checks(&self, write_moved: &dyn Fn(u64) -> bool) -> IndexRangeChecks {
        self.index_reads
            .iter()
            .filter(|&(&table, _)| write_moved(table) && !self.predicate_reads.contains(&table))
            .map(|(&table, reads)| (table, Arc::clone(&reads.ranges)))
            .collect()
    }

    /// The transaction's own snapshot: the one saved while it reads fresh for a DDL statement,
    /// else the one it reads under.
    fn snapshot(&self) -> &ReadView {
        self.fresh_reads
            .as_ref()
            .map_or(&self.pinned, |(_, saved)| saved)
    }
}

/// Undo entries per chunk of an [`UndoLog`]: 32 KiB of entries.
const UNDO_CHUNK: usize = 512;

/// A transaction's undo list, oldest entry first, kept in chunks of at most [`UNDO_CHUNK`]
/// entries. A large transaction grows it by one small chunk at a time: nothing already written
/// is copied as it grows, and no single allocation grows with the transaction, so the memory a
/// large load held goes back to the allocator in pieces it reuses.
///
/// Every chunk but the last is full, so the list holds room for at most one chunk of entries
/// more than it has, however small the runs it took in.
#[derive(Debug, Default)]
struct UndoLog {
    chunks: Vec<Vec<UndoOp>>,
    len: usize,
    /// The room of the first chunk when the list was made for a run known to be smaller than a
    /// chunk (see [`for_run`](Self::for_run)); zero for a full chunk.
    first_room: usize,
}

impl UndoLog {
    /// An empty list for a run of at most `entries` entries: its first chunk is made no larger
    /// than the run, so a run of one entry does not allocate a whole chunk it hands over.
    const fn for_run(entries: usize) -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
            first_room: if entries < UNDO_CHUNK { entries } else { 0 },
        }
    }

    /// The room a new chunk is made with: a full chunk, except the first one of a short run.
    const fn next_room(&self) -> usize {
        if self.chunks.is_empty() && self.first_room > 0 {
            self.first_room
        } else {
            UNDO_CHUNK
        }
    }

    /// How many more entries the last chunk takes without growing.
    fn room_in_last(&self) -> usize {
        self.chunks
            .last()
            .map_or(0, |c| c.capacity().min(UNDO_CHUNK).saturating_sub(c.len()))
    }

    fn push(&mut self, op: UndoOp) {
        if self.room_in_last() == 0 {
            self.chunks.push(Vec::with_capacity(self.next_room()));
        }
        if let Some(chunk) = self.chunks.last_mut() {
            chunk.push(op);
        }
        self.len += 1;
    }

    /// Move every entry of `other` to the end, in order. The last chunk is topped up first, so
    /// no chunk short of full is left behind it. A chunk of `other` still at least half full
    /// after that is then taken over as it is, without copying its entries; the entries of a
    /// smaller one go into a new full chunk. Nothing already in the list is copied.
    fn append(&mut self, other: Self) {
        self.len += other.len;
        for mut chunk in other.chunks {
            let room = self.room_in_last().min(chunk.len());
            if room > 0
                && let Some(last) = self.chunks.last_mut()
            {
                last.extend(chunk.drain(..room));
            }
            if chunk.is_empty() {
                continue;
            }
            if chunk.len() * 2 >= UNDO_CHUNK.max(chunk.capacity()) {
                self.chunks.push(chunk);
            } else {
                let mut fresh = Vec::with_capacity(UNDO_CHUNK);
                fresh.append(&mut chunk);
                self.chunks.push(fresh);
            }
        }
    }

    const fn len(&self) -> usize {
        self.len
    }

    const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The entries, oldest first (`rev` for newest first).
    fn iter(&self) -> impl DoubleEndedIterator<Item = &UndoOp> {
        self.chunks.iter().flatten()
    }

    /// Take the newest entry.
    fn pop(&mut self) -> Option<UndoOp> {
        loop {
            let chunk = self.chunks.last_mut()?;
            if let Some(op) = chunk.pop() {
                self.len -= 1;
                if chunk.is_empty() {
                    self.chunks.pop();
                }
                return Some(op);
            }
            self.chunks.pop();
        }
    }

    /// Split off the entries from position `at` on (the work since a savepoint), leaving the
    /// first `at`.
    fn split_off(&mut self, at: usize) -> Self {
        if at >= self.len {
            return Self::default();
        }
        // The chunk that holds position `at`, and how many entries come before it.
        let mut before = 0;
        let mut index = 0;
        for chunk in &self.chunks {
            if before + chunk.len() > at {
                break;
            }
            before += chunk.len();
            index += 1;
        }
        let mut tail = self.chunks.split_off(index);
        if let Some(first) = tail.first_mut()
            && at > before
        {
            let rest = first.split_off(at - before);
            self.chunks.push(std::mem::replace(first, rest));
        }
        let tail_len = self.len - at;
        self.len = at;
        Self {
            chunks: tail,
            len: tail_len,
            first_room: 0,
        }
    }
}

/// The inverse of one applied write, replayed newest-first on rollback. Row ops carry the whole
/// previous **encoded** leaf value (header + tuple), so replay restores the version chain
/// exactly.
///
/// A transaction holds one entry per row and per index entry it writes until it ends, so the
/// enum is kept small: the variants for a dropped object, which are rare and hold that object's
/// whole state, keep it behind a box (see `undo_entry_stays_small`).
#[derive(Debug)]
enum UndoOp {
    Inserted {
        table: u64,
        row_id: u64,
    },
    Updated {
        table: u64,
        row_id: u64,
        old: Vec<u8>,
        /// The arena slot this update parked the superseded version in. Undo restores `old`
        /// (whose own chain pointer predates the update), disconnecting the slot from every
        /// chain — it is queued as an orphan for purge to free once the abort settles.
        undo_idx: u64,
    },
    Deleted {
        table: u64,
        row_id: u64,
        old: Vec<u8>,
    },
    CreatedTable {
        table: u64,
    },
    DroppedTable {
        table: u64,
        state: Box<TableState>,
    },
    CreatedIndex {
        index: u64,
    },
    DroppedIndex {
        index: u64,
        state: Box<IndexState>,
    },
    IndexInserted {
        index: u64,
        key: Vec<u8>,
        row_id: u64,
        /// The row's previous alive key this insert dead-stamped (an `UPDATE` moved the row to a
        /// new key); revived on undo.
        stamped: Option<Vec<u8>>,
    },
    IndexDeleted {
        index: u64,
        key: Vec<u8>,
        row_id: u64,
        /// The removed entry's stamps, restored exactly on undo.
        meta: EntryMeta,
    },
    AddedConstraint {
        table: u64,
        name: String,
    },
    DroppedConstraint {
        table: u64,
        state: Box<UniqueState>,
    },
    AddedCheck {
        table: u64,
        name: String,
    },
    DroppedCheck {
        table: u64,
        state: Box<CheckState>,
    },
    AddedForeignKey {
        name: String,
        child_table: u64,
    },
    DroppedForeignKey {
        state: Box<FkState>,
    },
    AnalyzedTable {
        table: u64,
        previous: Option<Box<TableStats>>,
    },
    CreatedSequence {
        id: u64,
        name: String,
    },
    /// A sequence this transaction dropped, with its definition and counter, so a rollback puts
    /// it back exactly as it was.
    DroppedSequence {
        id: u64,
        state: Box<SequenceState>,
    },
    AlteredSchema {
        table: u64,
        previous: Box<TableSchema>,
        previous_version: u32,
        new_version: u32,
    },
    CreatedSchema {
        id: u64,
        name: String,
    },
    DroppedSchema {
        id: u64,
        name: String,
    },
}

#[allow(
    clippy::significant_drop_tightening,
    reason = "each sharded guard IS the critical section of its domain: dropping it earlier \
              than its last use would race the very invariant it guards (see the latching \
              discipline on the struct docs)"
)]
impl BtreeEngine {
    /// A new empty in-memory engine.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the per-transaction uncommitted-write-memory ceiling (bytes), returning the engine.
    /// `None` (the default) means unlimited. With `Some(limit)`, a transaction whose accumulated
    /// row writes would exceed `limit` is rejected with [`Error::OutOfMemory`] and aborts, so one
    /// oversized transaction fails loudly instead of exhausting process memory. Intended to be
    /// called once, right after [`new`](Self::new) / [`open`](Self::open), before the engine is
    /// shared.
    #[must_use]
    pub const fn with_max_txn_write_bytes(mut self, limit: Option<u64>) -> Self {
        self.max_txn_write_bytes = limit;
        self
    }

    /// Keep changed pages in memory until the next checkpoint instead of spilling them, so the
    /// resident ceiling refuses writes once they fill it. Call right after
    /// [`open`](Self::open), before any write.
    #[must_use]
    pub fn without_page_spill(self) -> Self {
        if let Err(e) = self.store.disable_spill() {
            tracing::warn!(error = %e, "could not turn page spill off");
        }
        self
    }

    /// Set the resident-memory ceiling (bytes), returning the engine: it bounds the page cache
    /// (clean pages are evicted to stay under it, and on an engine opened on a path, changed
    /// pages spill to a scratch file beside the log when nothing clean is left to evict) and
    /// refuses a row `insert` or `update` with [`Error::OutOfMemory`] once index entries, plus
    /// the changed pages that cannot spill, reach it. `None` (the default) means unlimited.
    /// Complements [`with_max_txn_write_bytes`](Self::with_max_txn_write_bytes): that bounds one
    /// in-flight transaction, this bounds what the whole engine holds. Intended to be called
    /// once, right after [`new`](Self::new) / [`open`](Self::open), before the engine is shared,
    /// so recovery always completes unbounded.
    #[must_use]
    pub fn with_max_total_resident_bytes(mut self, limit: Option<u64>) -> Self {
        self.max_total_resident_bytes = limit;
        self.store.set_capacity_bytes(limit);
        self
    }

    /// Bytes the engine holds that no eviction can release: dirty pages when they cannot spill
    /// (they differ from the last image) and every secondary index entry. The resident ceiling
    /// is enforced against this, since clean pages leave the cache on demand.
    fn pinned_bytes(&self) -> Result<u64> {
        // Changed pages count only when they cannot leave memory; with a spill file they can.
        let mut total = if self.store.can_spill() {
            0
        } else {
            self.store.dirty_bytes()
        };
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        for idx in cat.indexes.values() {
            let bytes = idx.data.read().map_err(|_| poisoned())?.bytes;
            total = total.saturating_add(bytes);
        }
        Ok(total)
    }

    /// The last log position recovery accepted when this engine opened: everything durable for
    /// a plain open, the cut point for a bounded one.
    pub const fn recovered_up_to(&self) -> u64 {
        self.recovered_up_to
    }

    /// Make the engine a standby, or promote it: a standby serves reads, applies the segments
    /// a primary archives ([`apply_shipped_segment`](Self::apply_shipped_segment)), and refuses
    /// to commit a write or advance a sequence of its own. Promotion is `set_standby(false)`;
    /// the engine then continues the primary's history as its own.
    pub fn set_standby(&self, standby: bool) {
        self.standby.store(standby, Ordering::Release);
    }

    /// Whether the engine is a standby.
    pub fn is_standby(&self) -> bool {
        self.standby.load(Ordering::Acquire)
    }

    /// Apply one archived log segment shipped from the primary this standby follows: the
    /// records past the position already applied are replayed onto the store and appended to
    /// this engine's own log under their primary positions, so they survive a restart. The
    /// segment must follow directly on what is applied (a segment that starts past it is a gap
    /// and is refused; one that overlaps, as a crash between archiving and truncation leaves,
    /// is applied once). A transaction that begins in a segment ends in it, since the primary
    /// checkpoints only on a quiet engine; puts without an ending belong to a transaction the
    /// primary's crash cut off and are skipped, as the primary's own recovery skipped them. A
    /// segment with a torn tail (still being copied in) applies nothing until it is complete.
    /// New transactions are held for at most `max_wait` while the running ones end; if they do
    /// not, nothing is applied.
    ///
    /// # Errors
    /// Refused on a writable engine, on a corrupt segment, on a gap, or after an earlier apply
    /// could not make its records durable; propagates replay and log errors.
    pub fn apply_shipped_segment(&self, bytes: &[u8], max_wait: Duration) -> Result<ShipOutcome> {
        let key = self.data_key.clone();
        self.apply_shipped_segment_with_key(bytes, max_wait, key.as_deref())
    }

    /// [`apply_shipped_segment`](Self::apply_shipped_segment) for a segment sealed under `key`,
    /// the data key of the primary's archive (`None`: an unencrypted archive). The records are
    /// sealed again under this engine's own key as they are appended to its log.
    ///
    /// # Errors
    /// As [`apply_shipped_segment`](Self::apply_shipped_segment); a record that fails
    /// authentication refuses the segment.
    pub fn apply_shipped_segment_with_key(
        &self,
        bytes: &[u8],
        max_wait: Duration,
        key: Option<&DataKey>,
    ) -> Result<ShipOutcome> {
        let refuse =
            |msg: String| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, msg));
        if !self.is_standby() {
            return Err(Error::ReadOnly(
                "only a standby applies shipped segments; this engine is writable".to_owned(),
            ));
        }
        self.ensure_healthy()?;
        let Some(wal_mutex) = &self.wal else {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "nusadb-btree: the in-memory engine has no log to ship into",
            )));
        };
        if key.is_some() != self.data_key.is_some() {
            return Err(refuse(
                "nusadb-btree: the shipped segment and this standby disagree on encryption; \
                 both or neither must be encrypted"
                    .to_owned(),
            ));
        }
        let seal = key.map(DataKey::log_seal);
        let prefix = nusadb_wal::recover_sealed_prefix(bytes, seal.as_ref()).map_err(|hole| {
            if hole.forged {
                refuse(format!(
                    "nusadb-btree: the shipped segment's record at byte {} fails \
                     authentication (altered, or sealed under another key)",
                    hole.at
                ))
            } else {
                refuse(format!(
                    "nusadb-btree: the shipped segment is corrupt at byte {}",
                    hole.at
                ))
            }
        })?;
        if usize::try_from(prefix.good_bytes).is_ok_and(|good| good < bytes.len()) {
            // A torn tail: a segment still being copied in. Applying its prefix could split a
            // transaction whose commit lies in the torn part, so nothing is applied until the
            // segment is complete.
            tracing::warn!(
                good_bytes = prefix.good_bytes,
                total_bytes = bytes.len(),
                "the shipped segment has a torn tail; waiting for a complete copy"
            );
            return Ok(ShipOutcome::NothingNew);
        }
        if self.apply_failed.load(Ordering::Acquire) {
            return Err(refuse(
                "nusadb-btree: an earlier apply could not make its records durable; restart the \
                 standby so its log is replayed afresh"
                    .to_owned(),
            ));
        }
        let applied = self.wal_last_lsn()?.unwrap_or(0);
        let Shipped {
            positions,
            records,
            replay,
        } = records_past(prefix.records, applied);
        let Some(&first) = positions.first() else {
            return Ok(ShipOutcome::NothingNew);
        };
        if first > applied + 1 {
            return Err(refuse(format!(
                "nusadb-btree: the shipped segment starts at log position {first} but this \
                 standby has applied up to {applied}; the segment in between is missing"
            )));
        }
        let (_hold, still_active, waited) = self.hold_admission_until_quiet(max_wait)?;
        if still_active > 0 {
            return Ok(ShipOutcome::StillBusy {
                active: still_active,
                waited,
            });
        }
        warn_cut_off_transactions(&records);
        // The commit gate keeps a checkpoint out from the replay to the append: an image taken
        // in between would hold the rows under the old position and the appended records would
        // replay them a second time at the next open.
        let _gate = self.commit_gate.lock().map_err(|_| poisoned())?;
        // A replay that fails part way leaves memory ahead of the log: the standby stops.
        let replayed = self.replay(&replay);
        self.guarded(replayed)?;
        self.data_version.fetch_add(1, Ordering::SeqCst);
        // Indexes the primary gave one name in two schemas raise this directory's format too,
        // before their records are in its log, and so does what else the catalog holds.
        if let Err(e) = self.raise_for_catalog() {
            self.apply_failed.store(true, Ordering::Release);
            return Err(e);
        }
        // Durable under the primary's positions: a restart replays them from this log like any
        // committed history, and the next segment must follow on the last of them. A failure
        // here leaves memory ahead of the log; further applies and checkpoints are refused
        // until a restart, and the image stamp is not raised by what never became durable.
        let last = match append_shipped(wal_mutex, applied, &positions, &records) {
            Ok(last) => last,
            Err(e) => {
                self.apply_failed.store(true, Ordering::Release);
                return Err(e);
            },
        };
        self.last_applied_txn
            .fetch_max(highest_ended_txn(&replay), Ordering::AcqRel);
        Ok(ShipOutcome::Applied {
            records: records.len(),
            first,
            last,
            waited,
        })
    }

    /// Number the next log record past `lsn`, whatever the log holds now. A restore uses it to
    /// start the restored database's history past every position its archive already names.
    fn advance_lsn_past(&self, lsn: u64) -> Result<()> {
        let Some(wal_mutex) = &self.wal else {
            return Ok(());
        };
        let mut wal = wal_mutex.lock().map_err(|_| poisoned())?;
        wal.writer.advance_past(nusadb_core::Lsn(lsn));
        Ok(())
    }

    /// The names of every sequence the engine holds, in no particular order. Sequences are not
    /// transactional, so this is the engine's whole list, whatever any transaction sees.
    ///
    /// # Errors
    /// Fails only on a poisoned sequence lock.
    pub fn sequence_names(&self) -> Result<Vec<String>> {
        let seqs = self.seqs.lock().map_err(|_| poisoned())?;
        Ok(seqs.seq_by_name.keys().cloned().collect())
    }

    /// The position of the last record written to the durable log, `None` for the in-memory
    /// engine. A restore target given as a log position refers to these numbers.
    pub fn wal_last_lsn(&self) -> Result<Option<u64>> {
        let Some(wal_mutex) = &self.wal else {
            return Ok(None);
        };
        let wal = wal_mutex.lock().map_err(|_| poisoned())?;
        Ok(Some(wal.writer.next_lsn().0.saturating_sub(1)))
    }

    /// Current resident footprint (bytes) the global resident-memory ceiling
    /// ([`with_max_total_resident_bytes`](Self::with_max_total_resident_bytes)) bounds: the
    /// in-memory page store **plus** the secondary/backing indexes, whose entries live in memory
    /// too. Counting the indexes is what lets a bulk load into an indexed
    /// table reach the ceiling and reject gracefully instead of growing the index maps until the OS
    /// OOM-kills the server. Observability for monitoring and tests.
    ///
    /// # Errors
    /// Fails only on a poisoned store or catalog lock.
    pub fn resident_bytes(&self) -> Result<u64> {
        let mut total = self.store.resident_bytes()?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        for idx in cat.indexes.values() {
            let bytes = idx.data.read().map_err(|_| poisoned())?.bytes;
            total = total.saturating_add(bytes);
        }
        Ok(total)
    }

    /// Open (or create) a **durable** engine over the WAL file at `path`.
    ///
    /// Recovery replays the durable log prefix in two passes — pass 1 collects the committed
    /// transaction set, pass 2 re-applies committed operations in log order — then truncates
    /// any torn tail (so later appends are never stranded behind garbage) and resumes the
    /// writer past the last durable LSN.
    ///
    /// # Errors
    /// Propagates file I/O errors and reports an undecodable foreign record loudly.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_impl(path.as_ref(), RecoveryTarget::Latest, None, false, None)
    }

    /// [`open`](Self::open) with every option: an archive, standby mode, and the master key of
    /// an encrypted database (see [`OpenOptions`]).
    ///
    /// # Errors
    /// As [`open`](Self::open); an encrypted database without its key or with another one, and
    /// an unencrypted database that holds data when a key is given, are refused before anything
    /// of the database is written.
    pub fn open_with(path: impl AsRef<Path>, options: OpenOptions) -> Result<Self> {
        Self::open_impl(
            path.as_ref(),
            RecoveryTarget::Latest,
            options.archive,
            options.standby,
            options.master_key.as_deref(),
        )
    }

    /// Whether the database is encrypted.
    pub const fn is_encrypted(&self) -> bool {
        self.data_key.is_some()
    }

    /// The data format of the database's files: format 3 when it is encrypted, 2 otherwise, 5
    /// and 4 once two schemas have held indexes of one name, and 7 and 6 once a durable table has
    /// had a `json` column, and 9 and 8 once the SQL catalogs have filed a type, a domain or a
    /// materialized view by schema.
    fn data_format(&self) -> u32 {
        let base = if self.data_key.is_some() {
            crate::format::ENCRYPTED_FORMAT_VERSION
        } else {
            crate::format::PLAIN_FORMAT_VERSION
        };
        if self.schema_type_names.load(Ordering::Acquire) {
            crate::format::with_schema_type_names(base)
        } else if self.json_text.load(Ordering::Acquire) {
            crate::format::with_json_text(base)
        } else if self.schema_index_names.load(Ordering::Acquire) {
            crate::format::with_schema_index_names(base)
        } else {
            base
        }
    }

    /// Before an index on `table` takes the name `key` holds in its schema: when another schema's
    /// index holds the same name, raise the database's data format so that a release keeping one
    /// index per name refuses the directory instead of reading a table through the other schema's
    /// index. The format file (and the archive's) is written and synced first, so no such pair is
    /// ever on disk under the old number.
    ///
    /// Indexes of temporary tables do not count: they never reach the log, the checkpoint image, a
    /// backup or a standby, so no other release can ever read them.
    ///
    /// # Errors
    /// The format file cannot be written.
    fn allow_repeated_index_name(
        &self,
        cat: &Catalog,
        table: u64,
        key: &(String, String),
    ) -> Result<()> {
        if self.schema_index_names.load(Ordering::Acquire)
            || !cat.table_is_durable(table)
            || !cat.idx_by_name.iter().any(|((schema, name), id)| {
                *name == key.1 && *schema != key.0 && cat.index_is_durable(*id)
            })
        {
            return Ok(());
        }
        self.raise_schema_index_names()
    }

    /// Raise the data format when the catalog holds an index name in two schemas.
    ///
    /// # Errors
    /// The format file cannot be written.
    fn raise_if_index_names_repeat(&self) -> Result<()> {
        if self.schema_index_names.load(Ordering::Acquire) {
            return Ok(());
        }
        let repeated = {
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            let mut seen: HashMap<&str, &str> = HashMap::new();
            cat.idx_by_name
                .iter()
                .filter(|(_, id)| cat.index_is_durable(**id))
                .any(|((schema, name), _)| seen.insert(name, schema).is_some_and(|s| s != schema))
        };
        if repeated {
            self.raise_schema_index_names()?;
        }
        Ok(())
    }

    /// Record the data format that allows index names repeated across schemas.
    ///
    /// # Errors
    /// The format file cannot be written.
    fn raise_schema_index_names(&self) -> Result<()> {
        let raised = crate::format::with_schema_index_names(self.data_format());
        self.record_raised_format(raised)?;
        self.schema_index_names.store(true, Ordering::Release);
        Ok(())
    }

    /// Before a durable table holds a `json` column (`columns` is what it will have): raise the
    /// database's data format so that a release storing `json` in its normalized form refuses the
    /// directory instead of reading a value kept as its input text. The format file (and the
    /// archive's) is written and synced first, so no such value is ever on disk under the old
    /// number.
    ///
    /// # Errors
    /// The format file cannot be written.
    fn allow_json_text(&self, durable: bool, columns: &[nusadb_core::ColumnDef]) -> Result<()> {
        if self.json_text.load(Ordering::Acquire)
            || !durable
            || !columns.iter().any(|c| holds_json_text(c.ty))
        {
            return Ok(());
        }
        self.raise_json_text()
    }

    /// Raise the data format when the catalog holds a durable table with a `json` column.
    ///
    /// # Errors
    /// The format file cannot be written.
    fn raise_if_json_columns(&self) -> Result<()> {
        if self.json_text.load(Ordering::Acquire) {
            return Ok(());
        }
        let holds = {
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            cat.tables.iter().any(|(id, t)| {
                cat.table_is_durable(*id) && t.schema.columns.iter().any(|c| holds_json_text(c.ty))
            })
        };
        if holds {
            self.raise_json_text()?;
        }
        Ok(())
    }

    /// Record the data format that allows `json` values kept as their input text.
    ///
    /// # Errors
    /// The format file cannot be written.
    fn raise_json_text(&self) -> Result<()> {
        let raised = crate::format::with_json_text(self.data_format());
        self.record_raised_format(raised)?;
        self.json_text.store(true, Ordering::Release);
        Ok(())
    }

    /// Raise the data format to what the catalog holds needs: index names repeated across
    /// schemas, a `json` column, or the marker of SQL catalogs that file types by schema.
    ///
    /// # Errors
    /// The format file cannot be written.
    fn raise_for_catalog(&self) -> Result<()> {
        self.raise_if_index_names_repeat()?;
        self.raise_if_json_columns()?;
        self.raise_if_schema_type_names()
    }

    /// Before the durable table `name` of `schema` is created or takes that name: when it is
    /// [`nusadb_core::engine::SCHEMA_TYPE_NAMES_CATALOG`], raise the database's data format so that
    /// a release whose SQL catalogs know types, domains and materialized views of the default
    /// schema only refuses the directory instead of misreading the catalogs that name them by
    /// schema. The format file (and the archive's) is written and synced first, so no such catalog
    /// row is ever on disk under the old number.
    ///
    /// # Errors
    /// The format file cannot be written.
    fn allow_schema_type_names(&self, durable: bool, schema: &str, name: &str) -> Result<()> {
        if self.schema_type_names.load(Ordering::Acquire)
            || !durable
            || !marks_schema_type_names(schema, name)
        {
            return Ok(());
        }
        self.raise_schema_type_names()
    }

    /// Raise the data format when the catalog holds the table
    /// [`nusadb_core::engine::SCHEMA_TYPE_NAMES_CATALOG`].
    ///
    /// # Errors
    /// The format file cannot be written.
    fn raise_if_schema_type_names(&self) -> Result<()> {
        if self.schema_type_names.load(Ordering::Acquire) {
            return Ok(());
        }
        let holds = {
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            cat.tables.iter().any(|(id, t)| {
                cat.table_is_durable(*id)
                    && marks_schema_type_names(&t.schema.schema, &t.schema.name)
            })
        };
        if holds {
            self.raise_schema_type_names()?;
        }
        Ok(())
    }

    /// Record the data format that allows SQL catalogs filing types, domains and materialized
    /// views by schema.
    ///
    /// # Errors
    /// The format file cannot be written.
    fn raise_schema_type_names(&self) -> Result<()> {
        let raised = crate::format::with_schema_type_names(self.data_format());
        self.record_raised_format(raised)?;
        self.schema_type_names.store(true, Ordering::Release);
        Ok(())
    }

    /// Write `raised` to the format file beside the log and to the archive's, when there are.
    ///
    /// # Errors
    /// A format file cannot be written.
    fn record_raised_format(&self, raised: u32) -> Result<()> {
        if let Some(wal) = &self.wal {
            let path = wal.lock().map_err(|_| poisoned())?.path.clone();
            crate::format::write_format(&path, raised)?;
        }
        if let Some(dir) = &self.wal_archive
            && dir.is_dir()
        {
            crate::format::stamp_archive(dir, raised)?;
        }
        Ok(())
    }

    /// How the live log's records are sealed, when the database is encrypted.
    fn log_seal(&self) -> Option<nusadb_wal::RecordSeal> {
        self.data_key.as_ref().map(|key| key.log_seal())
    }

    /// [`open`](Self::open) as a standby: the engine is read-only from the first moment, so the
    /// checkpoint recovery may take at open is stamped like every other standby image.
    pub fn open_standby(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_impl(path.as_ref(), RecoveryTarget::Latest, None, true, None)
    }

    /// [`open`](Self::open) with a checkpoint archive: every checkpoint, the one recovery may
    /// take at open included, keeps the log segment it truncates in `archive` as
    /// `<covered lsn>.log` and links (or copies) the image it publishes there as
    /// `<covered lsn>.ckpt`. Together the files let
    /// [`restore_from_archive`](Self::restore_from_archive) rebuild the database as of any log
    /// position or moment they cover. The archive must be given here, not attached later: a
    /// checkpoint taken before it is known would truncate a segment the archive never sees.
    pub fn open_with_archive(
        path: impl AsRef<Path>,
        archive: Option<std::path::PathBuf>,
    ) -> Result<Self> {
        Self::open_impl(path.as_ref(), RecoveryTarget::Latest, archive, false, None)
    }

    /// [`open`](Self::open), replaying the log only up to `target`: every record past a log
    /// position, or every record from the first commit stamped after a moment, is left out, and
    /// a transaction without its commit marker inside the replayed prefix counts as never
    /// committed. The state that results is then checkpointed at once, so the directory holds
    /// exactly that state and the later records are gone. An image already past the target is
    /// refused; a restore then starts from an older archived image.
    pub fn open_until(path: impl AsRef<Path>, target: RecoveryTarget) -> Result<Self> {
        Self::open_impl(path.as_ref(), target, None, false, None)
    }

    /// [`open_until`](Self::open_until) for a database that may be encrypted under `master_key`.
    ///
    /// # Errors
    /// As [`open_until`](Self::open_until) and [`open_with`](Self::open_with).
    pub fn open_until_with_key(
        path: impl AsRef<Path>,
        target: RecoveryTarget,
        master_key: Option<&MasterKey>,
    ) -> Result<Self> {
        Self::open_impl(path.as_ref(), target, None, false, master_key)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "recovery reads as one sequence: lock, key, format, image, log, writer, archive"
    )]
    fn open_impl(
        path: &Path,
        target: RecoveryTarget,
        archive: Option<std::path::PathBuf>,
        standby: bool,
        master_key: Option<&MasterKey>,
    ) -> Result<Self> {
        // First, before any file of the database is read, created or removed: nobody else may
        // have it open.
        let dir_lock = lock_database(path)?;
        // Then the key, before anything is written: an encrypted database without its key or
        // with another one, or an unencrypted database with data while a key is given, is
        // refused with every file as it was.
        let key_check = crate::crypt::check_database(path, master_key)?;
        let data_key = match key_check {
            KeyCheck::Plain => None,
            KeyCheck::Encrypted(key) => Some(Arc::new(key)),
            KeyCheck::New => {
                let master = master_key.ok_or_else(|| {
                    Error::Io(std::io::Error::other("nusadb-btree: no master key"))
                })?;
                // The envelope first: a directory with it and no data opens as an empty
                // encrypted database, never as an unencrypted one.
                Some(Arc::new(DataKey::create(
                    &crate::crypt::envelope_path(path),
                    master,
                )?))
            },
        };
        // Then the data format, before anything else of the database is read: a directory written
        // in a newer format is refused untouched (an older release would mistake log records it
        // does not know for a torn tail and cut them off).
        crate::format::check_format(path, data_key.is_some())?;
        let mut engine = Self::new();
        // The store holds it: it lives as long as anything can still reach the database's files.
        engine.store.hold_lock(dir_lock)?;
        engine.standby = AtomicBool::new(standby);
        engine.data_key = data_key;
        let recorded = crate::format::read_format(path)?;
        engine.schema_index_names =
            AtomicBool::new(recorded.is_some_and(crate::format::has_schema_index_names));
        engine.json_text = AtomicBool::new(recorded.is_some_and(crate::format::has_json_text));
        engine.schema_type_names =
            AtomicBool::new(recorded.is_some_and(crate::format::has_schema_type_names));
        if engine.data_key.is_some() {
            // Changed pages that leave memory are sealed under a key that never leaves the
            // process: the spill is scratch space, never read after the process ends.
            engine
                .store
                .enable_sealed_spill(open_spill_file(path)?, nusadb_wal::Sealer::ephemeral()?)?;
        } else {
            engine.store.enable_spill(open_spill_file(path)?)?;
        }
        if let Some(dir) = &archive {
            // An archive this engine will write to records the format of what it holds, and the
            // key envelope of an encrypted database.
            adopt_archive(dir, path, engine.data_key.as_deref())?;
            crate::format::stamp_archive(dir, engine.data_format())?;
            settle_pending_fork(dir)?;
        }
        engine.wal_archive = archive;
        // A checkpoint image, when present, replaces the log prefix it covers: recovery replays
        // the image's records first, then only the log records with an LSN past the image's
        // watermark.
        remove_leftover_scratch(path);
        let ImageContents {
            mut records,
            covered_lsn,
            pages,
        } = read_checkpoint_image(&ckpt_path(path), engine.data_key.as_deref())?;
        engine.attach_image_pages(path, pages)?;
        let image_time = image_commit_time(&records);
        if let Some(image_time) = image_time
            && target.is_before(covered_lsn, image_time)
        {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "nusadb-btree: the checkpoint image at {} is already past the restore target; \
                     restore from an older archived image",
                    path.display()
                ),
            )));
        }
        let mut last_good: u64 = 0;
        let mut last_lsn: u64 = covered_lsn;
        let mut accepted_up_to: u64 = covered_lsn;
        let mut accepted_commit_ms: u64 = image_time.unwrap_or(0);
        // Recovery must distinguish a torn *tail* (a crash mid-append — safe to truncate to the last
        // good record) from a *hole in the middle* of the log (bit-rot / a bad sector). Since the WAL
        // is the sole durable copy of the database (no checkpoint, volatile pages), truncating at a
        // mid-log hole would silently DROP every committed transaction past it AND destroy the
        // still-intact log evidence. The whole log is read into
        // memory and `recover_prefix` scans it with byte-level resync: on any corruption it looks for
        // a valid record *after* it (proof of a mid-log hole → refuse to open, file untouched), and
        // only truncates a torn/garbage tail with no valid record following. A CRC that now covers
        // the header (lsn + len) makes a zeroed bad sector or a corrupted length fail validation
        // instead of masquerading as a valid record and desyncing the scan.
        let log_seal = engine.log_seal();
        match std::fs::read(path) {
            Ok(buf) => match nusadb_wal::recover_sealed_prefix(&buf, log_seal.as_ref()) {
                Ok(prefix) => {
                    // Records at or before the image's watermark are already inside the image
                    // (a crash between the image rename and the log truncation leaves them
                    // behind); replaying them again would double-apply.
                    let mut past_target = false;
                    for (lsn, record) in prefix.records {
                        // New records are numbered past every position the log has ever
                        // held, replayed or not, so nothing written later can collide with a
                        // record recovery skipped.
                        last_lsn = last_lsn.max(lsn.0);
                        if past_target {
                            continue;
                        }
                        // Positions must climb: a record at or below the last accepted one is
                        // a copy (an archive segment overlapping its predecessor after a crash
                        // between archiving and truncation, or a live log re-appended to a
                        // restore), never a new write, and is replayed once.
                        if lsn.0 <= accepted_up_to {
                            continue;
                        }
                        // The records run in commit order, so the first one past the target
                        // ends the replayed prefix; what follows is not part of the target.
                        if target.excludes(lsn.0, &record) {
                            past_target = true;
                            continue;
                        }
                        accepted_up_to = lsn.0;
                        if let WalRecord::CommitTxn { unix_ms, .. } = &record {
                            accepted_commit_ms = *unix_ms;
                        }
                        records.push(record);
                    }
                    last_good = prefix.good_bytes;
                },
                Err(hole) => return Err(mid_log_hole_error(path, &hole)),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => return Err(io_at("read", path)(e)),
        }
        engine.replay(&records)?;
        engine.last_applied_txn = AtomicU64::new(highest_ended_txn(&records));
        // Truncate the torn tail (if any) BEFORE appending: records written after garbage would
        // be unreachable to every future recovery.
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(io_at("open", path))?;
        file.set_len(last_good).map_err(io_at("truncate", path))?;
        file.sync_all().map_err(io_at("sync", path))?;
        // Duplicate the file descriptor once here, at open, and share it behind an `Arc`; each
        // commit then clones the `Arc` (a reference-count bump) instead of the descriptor.
        let sync = Arc::new(
            file.try_clone()
                .map_err(io_at("duplicate the handle of", path))?,
        );
        let mut writer_file = file;
        writer_file
            .seek(std::io::SeekFrom::End(0))
            .map_err(io_at("seek in", path))?;
        let mut writer = WalWriter::resume(writer_file, nusadb_core::Lsn(last_lsn + 1));
        if let Some(seal) = log_seal {
            writer = writer.with_seal(seal);
        }
        engine.recovered_up_to = accepted_up_to;
        engine.recovered_commit_ms = accepted_commit_ms;
        engine.wal = Some(Mutex::new(Wal {
            writer,
            sync,
            path: path.to_path_buf(),
        }));
        // The archive must belong to this history: one that already names a position past
        // everything this log has seen was written by another line (a database dropped and
        // created again under the same name, or a restore that never got published), and
        // checkpointing into it would silently land on names it already holds.
        if let Some(dir) = &engine.wal_archive
            && dir.is_dir()
        {
            refuse_foreign_archive(dir, last_lsn)?;
        }
        // A log that has grown past the threshold is folded into a fresh checkpoint image now,
        // while the engine is provably quiesced (no transaction has begun yet): the next open
        // replays the image plus an empty suffix instead of this whole history. Best-effort by
        // design — recovery has already succeeded, so this is pure optimization. A failure here
        // (disk full, a read-only forensic mount, a Windows AV lock on the new file) must never
        // turn a fully recovered database into one that refuses to open; log it and carry on.
        // Catalog entries an earlier build left pointing at a dropped table are removed before
        // anything else can trip over them. It reads the catalog maps only, so it costs nothing
        // when there is nothing to repair. A standby receives the primary's repair through the log.
        if !standby {
            engine.repair_orphaned_catalog();
        }
        if last_good >= AUTO_CHECKPOINT_ON_OPEN_BYTES
            && let Err(e) = engine.checkpoint()
        {
            tracing::warn!(error = %e, "open-time auto-checkpoint failed; continuing without it");
        }
        // A bounded replay left records past the target in the log; the checkpoint folds the
        // recovered state into a fresh image and truncates them, so the directory now IS the
        // target state and a later plain open cannot resurrect what was cut.
        if !matches!(target, RecoveryTarget::Latest) {
            engine.checkpoint_stamped(engine.seal_stamp())?;
        }
        // A directory whose indexes repeat a name across schemas is in a format that says so
        // (the format is raised before such an index is made; this keeps it so whatever wrote it).
        engine.raise_if_index_names_repeat()?;
        // So is a directory holding a table with a `json` column: this release may write such a
        // value as its input text, which an earlier release would misread. A directory an earlier
        // release wrote is raised here, at its first open, before anything is written to it.
        engine.raise_if_json_columns()?;
        // And a directory whose SQL catalogs file types, domains or materialized views by schema.
        engine.raise_if_schema_type_names()?;
        Ok(engine)
    }

    /// Remove the catalog entries that name a table which no longer exists: foreign keys whose
    /// referencing or referenced table is gone, and the `CHECK`, `PRIMARY KEY` / `UNIQUE`
    /// constraints and indexes of a gone table.
    ///
    /// Dropping a table through the SQL layer removes all of these first. An earlier build's
    /// `DROP SCHEMA ... CASCADE` dropped the member tables without them, so a foreign key into a
    /// dropped table refused every later delete from (or insert into) the table on its other end,
    /// and the dropped table's index names stayed taken. The removal runs as one logged
    /// transaction, so it is durable and the trees of the removed indexes are reclaimed like any
    /// dropped index's.
    ///
    /// Best-effort: it is skipped while a prepared transaction is pending (its catalog changes are
    /// not settled yet), and a failure is logged and rolled back, to be retried at the next open.
    fn repair_orphaned_catalog(&self) {
        let orphans = match self.orphaned_catalog_entries() {
            Ok(orphans) => orphans,
            Err(e) => {
                tracing::warn!(error = %e, "could not inspect the catalog for orphaned entries");
                return;
            },
        };
        if orphans.is_empty() {
            return;
        }
        let pending_prepared = self
            .txns
            .lock()
            .is_ok_and(|txns| !txns.prepared_gids.is_empty());
        if pending_prepared {
            tracing::warn!(
                entries = orphans.len(),
                "catalog entries of dropped tables are left in place while a prepared transaction \
                 is pending; they are removed at the next open"
            );
            return;
        }
        let result = (|| -> Result<()> {
            let txn = nusadb_core::StorageEngine::begin(self, IsolationLevel::default())?;
            let outcome = (|| -> Result<()> {
                for orphan in &orphans {
                    match orphan {
                        Orphan::Constraint { table, name, .. } => {
                            nusadb_core::StorageEngine::drop_constraint(
                                self,
                                txn,
                                TableId(*table),
                                name,
                            )?;
                        },
                        Orphan::Index { index, .. } => {
                            // A constraint's drop above also drops its backing index.
                            if self
                                .catalog
                                .read()
                                .map_err(|_| poisoned())?
                                .indexes
                                .contains_key(index)
                            {
                                nusadb_core::StorageEngine::drop_index(self, txn, IndexId(*index))?;
                            }
                        },
                    }
                }
                Ok(())
            })();
            match outcome {
                Ok(()) => nusadb_core::StorageEngine::commit(self, txn),
                Err(e) => {
                    let _ = nusadb_core::StorageEngine::rollback(self, txn);
                    Err(e)
                },
            }
        })();
        match result {
            Ok(()) => {
                // Each foreign key by name: it is what refused the statements on its other end.
                // The rest are the dropped tables' own constraints and indexes, summed up.
                let mut rest = 0usize;
                for orphan in &orphans {
                    match orphan {
                        Orphan::Constraint {
                            name,
                            what: "foreign key",
                            ..
                        } => tracing::warn!(
                            constraint = %name,
                            "removed foreign key \"{name}\": a table it belonged to or \
                             referenced no longer exists"
                        ),
                        _ => rest += 1,
                    }
                }
                if rest > 0 {
                    tracing::warn!(
                        entries = rest,
                        "removed {rest} constraint(s) and index(es) left behind by dropped tables"
                    );
                }
            },
            Err(e) => tracing::warn!(
                error = %e,
                "could not remove the catalog entries of dropped tables; retried at the next open"
            ),
        }
    }

    /// The catalog entries [`Self::repair_orphaned_catalog`] removes, in a safe drop order:
    /// foreign keys first (a key constraint they reference cannot go before them), then checks
    /// and key constraints, then the remaining indexes.
    fn orphaned_catalog_entries(&self) -> Result<Vec<Orphan>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let live = |table: &u64| cat.tables.contains_key(table);
        let mut fks: Vec<Orphan> = cat
            .foreign_keys
            .values()
            .filter(|fk| !live(&fk.child_table) || !live(&fk.parent_table))
            .map(|fk| Orphan::Constraint {
                table: fk.child_table,
                name: fk.name.clone(),
                what: "foreign key",
            })
            .collect();
        fks.sort_by(|a, b| a.name().cmp(b.name()));
        let mut rest = Vec::new();
        for (table, checks) in cat.checks.iter().filter(|(t, _)| !live(t)) {
            rest.extend(checks.iter().map(|c| Orphan::Constraint {
                table: *table,
                name: c.name.clone(),
                what: "check constraint",
            }));
        }
        for (table, keys) in cat.constraints.iter().filter(|(t, _)| !live(t)) {
            rest.extend(keys.iter().map(|c| Orphan::Constraint {
                table: *table,
                name: c.name.clone(),
                what: "constraint",
            }));
        }
        rest.sort_by(|a, b| a.name().cmp(b.name()));
        // An index a removed constraint owns goes with that constraint.
        let owned: HashSet<u64> = cat
            .foreign_keys
            .values()
            .filter(|fk| !live(&fk.child_table) || !live(&fk.parent_table))
            .filter_map(|fk| fk_index(&cat, fk))
            .chain(
                cat.constraints
                    .iter()
                    .filter(|(t, _)| !live(t))
                    .flat_map(|(t, keys)| keys.iter().filter_map(|c| key_index(&cat, *t, c))),
            )
            .collect();
        let mut indexes: Vec<Orphan> = cat
            .indexes
            .iter()
            .filter(|(id, i)| !live(&i.def.table.0) && !owned.contains(id))
            .map(|(id, i)| Orphan::Index {
                index: *id,
                name: i.def.name.clone(),
            })
            .collect();
        indexes.sort_by(|a, b| a.name().cmp(b.name()));
        fks.extend(rest);
        fks.extend(indexes);
        Ok(fks)
    }

    /// Back the store with a physical image's page section, when the image has one: replay of
    /// its records then opens the tables at their roots, and every page loads from the image
    /// on first use.
    fn attach_image_pages(&self, path: &Path, pages: Option<ImagePages>) -> Result<()> {
        let dir = pages_dir(path);
        let mut keep = Vec::new();
        if let Some(pages) = pages {
            if let PageLayout::Segments { names, .. } = &pages.layout {
                keep.clone_from(names);
            }
            self.store.attach(open_page_file(
                &ckpt_path(path),
                &dir,
                pages,
                self.data_key.clone(),
            )?)?;
        }
        // A segment the published image does not read from was left by a checkpoint that
        // failed or crashed before naming it, or belongs to an image already replaced.
        remove_unreferenced_segments(&dir, keep.iter());
        Ok(())
    }

    /// Stop the engine after `error` struck in the middle of a change: record why, log it, and
    /// hand back the error the caller reports. Every later operation is refused (see
    /// [`ensure_healthy`](Self::ensure_healthy)).
    fn fail_stop(&self, error: &Error) -> Error {
        let reason = error.to_string();
        // A poisoned lock still logs: the error must never go unreported.
        let first = self.fault.lock().map_or(true, |mut fault| {
            let first = fault.is_none();
            if first {
                *fault = Some(reason.clone());
            }
            first
        });
        self.faulted.store(true, Ordering::Release);
        // Logged once, for the error that stopped it; later ones are its consequences.
        if first {
            tracing::error!(
                error = %reason,
                "a storage error interrupted a change; the database refuses all work until it is \
                 restarted, which recovers it from its log"
            );
        }
        stopped_error(&reason)
    }

    /// Run a change to the trees, an index or an undo: an error from it stops the engine.
    fn guarded<T>(&self, change: Result<T>) -> Result<T> {
        change.map_err(|e| self.fail_stop(&e))
    }

    /// Refuse to go on once the engine has stopped after a storage error.
    fn ensure_healthy(&self) -> Result<()> {
        if !self.faulted.load(Ordering::Acquire) {
            return Ok(());
        }
        let reason = self
            .fault
            .lock()
            .ok()
            .and_then(|fault| fault.clone())
            .unwrap_or_default();
        Err(stopped_error(&reason))
    }

    /// Why the engine stopped, if a storage error interrupted a change: it then refuses all work
    /// until it is restarted.
    pub fn fault(&self) -> Option<String> {
        if !self.faulted.load(Ordering::Acquire) {
            return None;
        }
        self.fault.lock().ok().and_then(|fault| fault.clone())
    }

    /// Under a checkpoint's quiesce every dead-stamp is settled (no transaction is active and no
    /// scan is open), so dead index ranges are dropped before the pages are written: an image
    /// never carries ranges a restart could not find again to purge. A failure part way stops
    /// the engine.
    fn drop_all_dead_ranges(&self, cat: &Catalog) -> Result<()> {
        for idx in cat.indexes.values() {
            let dropped = idx
                .data
                .write()
                .map_err(|_| poisoned())
                .and_then(|mut data| data.drop_dead_ranges(&self.store));
            self.guarded(dropped)?;
        }
        Ok(())
    }

    /// Every page of the trees and overflow chains still waiting in the purge queues.
    fn queued_pages(&self) -> Result<Vec<u64>> {
        let mut pages = Vec::new();
        for entry in self.dropped.lock().map_err(|_| poisoned())?.iter() {
            // A tree that cannot be walked (a damaged page) is left out: its pages then outlive a
            // restart, which is better than a checkpoint that fails every time until one.
            match self.dropped_tree_pages(entry) {
                Ok(tree) => pages.extend(tree.into_iter().map(|p| p.0)),
                Err(e) => tracing::warn!(
                    error = %e,
                    "a tree queued for purge could not be walked; its pages stay in the image"
                ),
            }
        }
        for entry in self.retired.lock().map_err(|_| poisoned())?.iter() {
            pages.extend(entry.pages.iter().map(|p| p.0));
        }
        Ok(pages)
    }

    /// Every page a temporary (non-durable) table or an index on one holds: the image carries
    /// them, since they are live, but no durable object owns them, so they are freed at open.
    fn temporary_pages(&self, cat: &Catalog) -> Result<Vec<u64>> {
        let mut pages = Vec::new();
        for (&id, t) in &cat.tables {
            if !cat.table_is_durable(id) {
                let tree = ClusteredTree::open(&*self.store, t.root_id());
                pages.extend(tree.pages()?.into_iter().map(|p| p.0));
            }
        }
        for idx in cat.indexes.values() {
            if !cat.table_is_durable(idx.def.table.0) {
                let data = idx.data.read().map_err(|_| poisoned())?;
                pages.extend(data.pages(&self.store)?.into_iter().map(|p| p.0));
            }
        }
        // In id order, so the image is the same bytes whichever order the catalog maps iterate.
        pages.sort_unstable();
        Ok(pages)
    }

    /// Queue `state`'s trees for purge to free once `txn` settles.
    fn queue_index_pages(&self, txn: u64, state: &IndexState) -> Result<()> {
        let data = state.data.read().map_err(|_| poisoned())?;
        self.dropped
            .lock()
            .map_err(|_| poisoned())?
            .push(DroppedPages {
                txn,
                root: data.root,
                alive_root: Some(data.alive_root),
            });
        Ok(())
    }

    /// Before `txn` updates or deletes a row of `table` (or, with `None`, rolls back, wholly or to
    /// a savepoint, which may undo writes in any table), read every streaming scan it has open there
    /// to its end: the rows it has not read yet are then the versions as of when it opened, as a
    /// scan read whole at open would give, not versions this write or undo produces. Taken with
    /// no other lock held.
    fn drain_open_scans(&self, txn: TxnId, table: Option<TableId>) -> Result<()> {
        let open: Vec<Arc<Mutex<StreamState>>> = {
            let views = self.scan_views.lock().map_err(|_| poisoned())?;
            views
                .views
                .values()
                .filter(|scan| scan.txn == txn.0 && table.is_none_or(|t| scan.table == t.0))
                .filter_map(|scan| scan.state.upgrade())
                .collect()
        };
        // Drain every scan even when one fails, so each is either complete or marked broken.
        let mut first = Ok(());
        for state in open {
            let drained = state
                .lock()
                .map_err(|_| poisoned())
                .and_then(|mut s| s.drain());
            if first.is_ok() {
                first = drained;
            }
        }
        first
    }

    /// Register a streaming scan of `range` on the table rooted at `root` under `view`. Called
    /// with `txns` held, so no purge snapshot falls between the view being taken and it being
    /// pinned.
    fn register_index_stream(
        &self,
        txn: TxnId,
        view: &ReadView,
        root: nusadb_core::PageId,
        table: u64,
        range: IndexRange,
    ) -> Result<(u64, Arc<Mutex<StreamState>>)> {
        let mut pin = view.clone();
        pin.active.insert(txn.0);
        pin.own = u64::MAX;
        let state = Arc::new(Mutex::new(StreamState {
            store: Arc::clone(&self.store),
            reclaim: Arc::clone(&self.reclaim),
            view: view.clone(),
            root,
            end: 0,
            cursor: 0,
            done: false,
            broken: false,
            buffered: std::collections::VecDeque::new(),
            index: Some(range),
        }));
        let key = ScanViews::register(
            &self.scan_views,
            OpenScan {
                pin,
                txn: txn.0,
                table,
                index: true,
                state: Arc::downgrade(&state),
            },
        )?;
        Ok((key, state))
    }

    /// Read to its end every index range scan `txn` has open on `table`: called before `txn`
    /// inserts into the table or changes an entry of one of its indexes, since an index scan
    /// (unlike a table scan) would otherwise reach the rows and entries that write adds.
    fn drain_open_index_scans(&self, txn: TxnId, table: TableId) -> Result<()> {
        let open: Vec<Arc<Mutex<StreamState>>> = {
            let views = self.scan_views.lock().map_err(|_| poisoned())?;
            views
                .views
                .values()
                .filter(|scan| scan.index && scan.txn == txn.0 && scan.table == table.0)
                .filter_map(|scan| scan.state.upgrade())
                .collect()
        };
        let mut first = Ok(());
        for state in open {
            let drained = state
                .lock()
                .map_err(|_| poisoned())
                .and_then(|mut s| s.drain());
            if first.is_ok() {
                first = drained;
            }
        }
        first
    }

    /// When `txn` commits or rolls back, read every streaming scan it still has open to its end
    /// and release its pin: a scan never reaches the store after its transaction is over, so
    /// nothing it could read survives a checkpoint as pages no one frees. Its remaining rows are
    /// served from its buffer. Never fails the commit or rollback: a scan that cannot be read to
    /// its end is closed with an error on its next read instead. Taken with no other lock held.
    fn finish_open_scans(&self, txn: TxnId) {
        if let Err(e) = self.drain_open_scans(txn, None) {
            tracing::warn!(txn = txn.0, error = %e, "an open scan could not be read ahead of its transaction's end");
        }
        if let Ok(mut views) = self.scan_views.lock() {
            views.views.retain(|_, scan| scan.txn != txn.0);
        }
    }

    /// The time an image sealing the recovered state should carry: that of the last commit it
    /// holds, so a later restore to a moment at or after that commit lands on the image itself.
    fn seal_stamp(&self) -> u64 {
        if self.recovered_commit_ms == 0 {
            unix_time_ms()
        } else {
            self.recovered_commit_ms
        }
    }

    /// Rebuild a database directory as of `target` from an archive written by
    /// [`open_with_archive`](Self::open_with_archive): the newest archived image not past the
    /// target, then every archived log segment after it (and `live_log`, the database's current
    /// log, when the target lies past the last checkpoint), replayed up to the target and sealed
    /// into a fresh image at `out_wal`'s directory, which must not yet hold a log or an image.
    ///
    /// The segments must join up: a segment whose first record lies beyond the end of the one
    /// before it is a gap (a pruned segment, or a live log copied after a checkpoint the archive
    /// lacks), and the restore is refused rather than replayed across it. Segments that overlap
    /// are fine; each record is replayed once.
    ///
    /// The restore forks the archive's history at the target: every archived segment and image
    /// past the cut point is moved into `superseded-<moment>/` under the archive, and the sealed
    /// image is archived in their place, so a database served again from the restored
    /// directory with the same archive continues one consistent line, and a later restore to a
    /// point the cut removed is refused (its records are gone) instead of resurrected.
    pub fn restore_from_archive(
        archive: &Path,
        target: RecoveryTarget,
        out_wal: &Path,
        live_log: Option<&Path>,
    ) -> Result<()> {
        Self::restore_from_archive_with_key(archive, target, out_wal, live_log, None)
    }

    /// [`restore_from_archive`](Self::restore_from_archive) for an archive that may be
    /// encrypted: an encrypted archive needs the master key its data key is sealed under, and
    /// the restored database is encrypted under the same data key (its envelope is copied in).
    ///
    /// # Errors
    /// As [`restore_from_archive`](Self::restore_from_archive); an encrypted archive without
    /// its key or with another one, or an unencrypted archive with a key, is refused before
    /// anything is written.
    pub fn restore_from_archive_with_key(
        archive: &Path,
        target: RecoveryTarget,
        out_wal: &Path,
        live_log: Option<&Path>,
        master_key: Option<&MasterKey>,
    ) -> Result<()> {
        let refuse =
            |msg: String| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg));
        // Held until the restore is published: no server may open the database meanwhile.
        if let Some(dir) = out_wal.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir).map_err(io_at("create the directory", dir))?;
        }
        let _target_lock = lock_database(out_wal)?;
        if out_wal.exists() || ckpt_path(out_wal).exists() {
            return Err(refuse(format!(
                "nusadb-btree: {} already holds a log or an image; restore into an empty database \
                 directory",
                out_wal.display()
            )));
        }
        // The restore is built under a scratch name and renamed into place only once the
        // archive has been forked, so a crash partway leaves a directory that opens as nothing
        // rather than one that could be served against a half-forked archive. Whatever an
        // earlier attempt left under that name is garbage.
        let scratch = restore_scratch_path(out_wal);
        let _ = std::fs::remove_file(&scratch);
        let _ = std::fs::remove_file(ckpt_path(&scratch));
        let _ = std::fs::remove_file(ckpt_tmp_path(&scratch));
        let _ = std::fs::remove_dir_all(pages_dir(&scratch));
        let _ = std::fs::remove_file(spill_path(&scratch));
        remove_format_files(&scratch);
        // The key, before anything of the archive or the destination changes.
        let archive_key = crate::crypt::archive_key(archive, master_key)?;
        // A restore that crashed between moving its pages into place and its image leaves
        // segments no image names.
        let _ = std::fs::remove_file(crate::crypt::envelope_path(&scratch));
        let _ = std::fs::remove_dir_all(pages_dir(out_wal));
        crate::format::check_archive(archive)?;
        // A fork an earlier restore left unfinished is settled before the archive is read.
        settle_pending_fork(archive)?;
        let outcome = Self::restore_into(
            archive,
            target,
            &scratch,
            out_wal,
            live_log,
            master_key,
            archive_key.as_ref(),
        );
        if outcome.is_err() {
            let _ = std::fs::remove_file(crate::crypt::envelope_path(&scratch));
            // A half-built destination would be refused by the next attempt; leave it empty,
            // and leave the archive either forked or untouched, never in between.
            let _ = std::fs::remove_file(&scratch);
            let _ = std::fs::remove_file(ckpt_path(&scratch));
            let _ = std::fs::remove_file(ckpt_tmp_path(&scratch));
            let _ = std::fs::remove_dir_all(pages_dir(&scratch));
            let _ = std::fs::remove_file(spill_path(&scratch));
            let _ = std::fs::remove_file(lock_path(&scratch));
            remove_format_files(&scratch);
            let _ = settle_pending_fork(archive);
        }
        outcome
    }

    /// The body of [`restore_from_archive`](Self::restore_from_archive): build the restored
    /// database at `scratch`, fork the archive, then publish it at `out_wal`.
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "the restore's paths and target, plus the keys of an encrypted archive; the steps \
                  read as one journaled sequence"
    )]
    fn restore_into(
        archive: &Path,
        target: RecoveryTarget,
        scratch: &Path,
        out_wal: &Path,
        live_log: Option<&Path>,
        master_key: Option<&MasterKey>,
        archive_key: Option<&DataKey>,
    ) -> Result<()> {
        let refuse =
            |msg: String| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg));
        let (images, segments) = list_archive(archive)?;
        let forks = fork_records(archive)?;
        let (base, target) = choose_base_image(archive, target, &images, &forks, archive_key)?;
        if archive_key.is_some() {
            // The restored database is sealed under the archive's data key, and is in the
            // encrypted format from the start.
            crate::crypt::copy_envelope(
                &crate::crypt::archive_envelope_path(archive),
                &crate::crypt::envelope_path(scratch),
            )?;
            // Index names repeated across schemas, or `json` values kept as their text, in what
            // the archive holds keep the format that says so.
            let recorded = crate::format::archive_format(archive)?;
            let format = if crate::format::has_schema_type_names(recorded) {
                crate::format::ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION
            } else if crate::format::has_json_text(recorded) {
                crate::format::ENCRYPTED_JSON_TEXT_FORMAT_VERSION
            } else if crate::format::has_schema_index_names(recorded) {
                crate::format::ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION
            } else {
                crate::format::ENCRYPTED_FORMAT_VERSION
            };
            crate::format::write_format(scratch, format)?;
        }
        let base_image = archive.join(format!("{base:020}.ckpt"));
        link_segments(
            &archive.join(ARCHIVE_PAGES),
            &image_segment_names(&base_image)?,
            &pages_dir(scratch),
        )?;
        let image = ckpt_path(scratch);
        if cfg!(windows) {
            // A copy with attributes of its own: the checkpoint below renames its new image over
            // this one, which Windows refuses for a read-only file.
            copy_through_handles(&base_image, &image)?;
        } else {
            std::fs::copy(&base_image, &image).map_err(io_from_to("copy", &base_image, &image))?;
        }
        let log_seal = archive_key.map(DataKey::log_seal);
        let chain = assemble_log(
            archive,
            target,
            scratch,
            base,
            &segments,
            live_log,
            log_seal.as_ref(),
        )?;
        if !chain.reached {
            // An image past where the chain ends means the history went on but the segments
            // that carry it are gone (pruned, or lost); stopping short would restore less than
            // the target without saying so.
            if let Some(&past) = images.iter().rfind(|&&l| l > chain.end) {
                return Err(refuse(format!(
                    "nusadb-btree: the archive's history continues to at least log position \
                     {past} but the segments after {} are missing; the target cannot be reached",
                    chain.end
                )));
            }
            match target {
                RecoveryTarget::Latest => {},
                RecoveryTarget::Lsn(bound) => {
                    return Err(refuse(format!(
                        "nusadb-btree: the history in {} ends at log position {}, before the \
                         restore target {bound}; pass the database's current log to reach it",
                        archive.display(),
                        chain.end
                    )));
                },
                RecoveryTarget::Time { unix_ms } => {
                    tracing::warn!(
                        target_unix_ms = unix_ms,
                        reached_lsn = chain.end,
                        "the archived history ends before the restore target; the restore holds \
                         everything up to its end"
                    );
                },
            }
        }
        let engine = Self::open_impl(scratch, target, None, false, master_key)?;
        let cut = engine.recovered_up_to();
        // Seal the target state into one image whose position lies past every position the
        // archive names, so the restored database's history can never be chained onto by a
        // file of the line it replaces, and never reuses one of their names. The image covers
        // the position before the next record, so that position itself must lie past them.
        let highest = images
            .iter()
            .chain(segments.iter())
            .copied()
            .fold(cut, u64::max)
            .max(chain.live_last)
            .max(engine.wal_last_lsn()?.unwrap_or(0));
        let past_highest = highest.checked_add(1).ok_or_else(|| {
            refuse("nusadb-btree: the archive's positions leave no room past them".to_owned())
        })?;
        engine.advance_lsn_past(past_highest)?;
        // The image carries the time of the last commit it holds, so a restore run again to
        // the same moment lands on this image and yields exactly this state.
        engine.checkpoint_stamped(engine.seal_stamp())?;
        let sealed_covers = engine.wal_last_lsn()?.unwrap_or(0);
        drop(engine);
        if sealed_covers <= highest {
            return Err(refuse(format!(
                "nusadb-btree: the sealed image covers {sealed_covers}, not past the archive's \
                 highest position {highest}"
            )));
        }
        // The fork, journaled: the marker names what a crash must finish. The sealed image is
        // archived first, so a fork found unfinished later is completed only when the cut state
        // it leads to exists, and is forgotten otherwise.
        let fork = PendingFork {
            cut,
            sealed: sealed_covers,
            superseded: superseded_dir_name(archive),
        };
        fork.write(archive)?;
        archive_segments(
            &pages_dir(scratch),
            &image_segment_names(&ckpt_path(scratch))?,
            archive,
            sealed_covers,
        )?;
        archive_image(
            &ckpt_path(scratch),
            &archive.join(format!("{sealed_covers:020}.ckpt")),
        )?;
        sync_dir(archive)?;
        fork.record(archive)?;
        fork.complete(archive)?;
        // Publish: the pages, then the image (with them, the database), then the empty log.
        if pages_dir(scratch).exists() {
            let (from, to) = (pages_dir(scratch), pages_dir(out_wal));
            std::fs::rename(&from, &to).map_err(io_from_to("rename", &from, &to))?;
            // The pages must be in place durably before the image that names them is.
            if let Some(dir) = out_wal.parent() {
                sync_dir(dir)?;
            }
        }
        // The key envelope and the format file before the image, so the published database
        // never lacks them.
        if archive_key.is_some() {
            let (from, to) = (
                crate::crypt::envelope_path(scratch),
                crate::crypt::envelope_path(out_wal),
            );
            std::fs::rename(&from, &to).map_err(io_from_to("rename", &from, &to))?;
        }
        let (from, to) = (
            crate::format::format_path(scratch),
            crate::format::format_path(out_wal),
        );
        std::fs::rename(&from, &to).map_err(io_from_to("rename", &from, &to))?;
        let (from, to) = (ckpt_path(scratch), ckpt_path(out_wal));
        std::fs::rename(&from, &to).map_err(io_from_to("rename", &from, &to))?;
        std::fs::rename(scratch, out_wal).map_err(io_from_to("rename", scratch, out_wal))?;
        if let Some(dir) = out_wal.parent() {
            sync_dir(dir)?;
        }
        let _ = std::fs::remove_file(spill_path(scratch));
        let _ = std::fs::remove_file(lock_path(scratch));
        PendingFork::clear(archive)
    }

    /// DST-only (`dst-fault` feature): arm the fault point so the NEXT group-leader fsync
    /// reports failure after its flush reached the file — the fsyncgate shape (the record
    /// can still hit disk although durability was reported failed). One-shot: the flag
    /// clears when it fires, so recovery and later commits sync normally.
    #[cfg(feature = "dst-fault")]
    pub fn dst_fail_next_fsync(&self) {
        self.dst_fail_next_fsync.store(true, Ordering::SeqCst);
    }

    /// DST-only (`dst-fault` feature): arm the fault point so the NEXT WAL append fails with an
    /// ENOSPC-shaped error *before* writing — nothing reaches the log. Use it to exercise the
    /// disk-full commit path: the commit-marker append fails, so the commit must abort the
    /// transaction cleanly (no partial durable state, locks released) and surface the error.
    /// One-shot: the flag clears when it fires, so a later retry commits normally.
    #[cfg(feature = "dst-fault")]
    pub fn dst_fail_next_wal_append(&self) {
        self.dst_fail_next_wal_append.store(true, Ordering::SeqCst);
    }

    /// Re-apply the committed operations of a recovered log, in log order. Post-recovery there
    /// are no live snapshots, so versions collapse: every replayed row is a fresh single
    /// version stamped with its original (committed) transaction id, and a committed delete
    /// simply removes the entry — semantically identical to the pre-crash visible state.
    ///
    /// A prepared transaction is read from its prepare records alone (the operations between its
    /// `PrepareBegin` and `Prepare` records; its earlier records are superseded by them). Committed
    /// later, they replay in place like any committed operation; still waiting at the end of the
    /// log, the transaction is set up again as prepared, its changes applied as uncommitted
    /// versions and its locks taken (see `prepared`). On a standby, a commit or abort marker for
    /// a transaction an earlier apply left prepared finishes it in memory where the marker stands.
    #[allow(
        clippy::too_many_lines,
        reason = "one log-order pass: the committed set, the prepare bounds and the standby's \
                  prepared transactions share the record cursor"
    )]
    fn replay(&self, records: &[WalRecord]) -> Result<()> {
        // Abort always wins: a transaction counts as committed iff it has a `CommitTxn` marker AND
        // no `AbortTxn` marker, regardless of the order the two appear in the log. That corner
        // exists — a commit whose fsync failed leaves the transaction active with its marker possibly
        // flushed; if the caller then rolls back, the abort marker is the truth and replay must not
        // resurrect the transaction. Tracking the two sets separately (rather than last-marker-wins)
        // makes the rule robust to any ordering, not just the monotonic one today's writer produces.
        let mut committed: HashSet<u64> = HashSet::new();
        let mut aborted: HashSet<u64> = HashSet::new();
        // Transactions with a complete prepare (a `Prepare` record) among the records.
        let mut prepared_here: HashSet<u64> = HashSet::new();
        for record in records {
            match record {
                WalRecord::CommitTxn { txn, .. } => {
                    committed.insert(txn.0);
                },
                WalRecord::AbortTxn { txn } => {
                    aborted.insert(txn.0);
                },
                _ => {
                    if let Some(txn) = wal::prepare_marker_txn(record) {
                        prepared_here.insert(txn);
                    }
                },
            }
        }
        committed.retain(|txn| !aborted.contains(txn));
        // Transactions an earlier apply (a standby's) left prepared in memory: their changes are
        // already applied, so only their ending is read here.
        let mut live_prepared: HashSet<u64> = {
            let t = self.txns.lock().map_err(|_| poisoned())?;
            t.prepared_gids.values().copied().collect()
        };
        // Recovery is single-threaded (the engine is not yet shared), so the domain guards are
        // taken once up front, in rank order.
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        let mut seqs = self.seqs.lock().map_err(|_| poisoned())?;
        let mut max_txn: u64 = 0;
        // Prepared transactions whose prepare records are open (between the two bounds).
        let mut program_open: HashSet<u64> = HashSet::new();
        // The prepare records of transactions not ended among the records, collected until
        // their `Prepare` record completes them.
        let mut programs: HashMap<u64, Vec<LoggedOp>> = HashMap::new();
        // Prepared transactions still waiting once the records are read, in prepare order.
        let mut waiting: Vec<prepared::Recovered> = Vec::new();
        for record in records {
            match record {
                WalRecord::CommitTxn { txn, .. } | WalRecord::AbortTxn { txn } => {
                    max_txn = max_txn.max(txn.0);
                    if live_prepared.remove(&txn.0) {
                        // The sequence domain ranks after `txns`; let it go while the
                        // transaction ends.
                        drop(seqs);
                        let commit = matches!(record, WalRecord::CommitTxn { .. })
                            && !aborted.contains(&txn.0);
                        self.finish_applied_prepared(&mut cat, txn.0, commit)?;
                        seqs = self.seqs.lock().map_err(|_| poisoned())?;
                    }
                },
                WalRecord::Put { .. } => {
                    let Some(op) = LoggedOp::from_record(record) else {
                        return Err(Error::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "nusadb-btree: foreign or corrupt record in the engine WAL",
                        )));
                    };
                    let txn = op.txn();
                    max_txn = max_txn.max(txn);
                    if live_prepared.contains(&txn) {
                        continue;
                    }
                    if prepared_here.contains(&txn) {
                        match op {
                            LoggedOp::PrepareBegin { .. } => {
                                program_open.insert(txn);
                            },
                            LoggedOp::Prepare {
                                gid,
                                owner,
                                database,
                                prepared_at_ms,
                                locks,
                                ..
                            } => {
                                program_open.remove(&txn);
                                if !committed.contains(&txn) && !aborted.contains(&txn) {
                                    waiting.push(prepared::Recovered {
                                        txn,
                                        gid,
                                        owner,
                                        database,
                                        prepared_at_ms,
                                        locks,
                                        ops: programs.remove(&txn).unwrap_or_default(),
                                    });
                                }
                            },
                            // Records written before the prepare are superseded by its own.
                            _ if !program_open.contains(&txn) => {},
                            _ if committed.contains(&txn) => {
                                Self::replay_op(&mut cat, &mut seqs, &self.store, &op)?;
                            },
                            _ if aborted.contains(&txn) => {},
                            // Still waiting: collected and applied, uncommitted, at the end.
                            _ => programs.entry(txn).or_default().push(op),
                        }
                        continue;
                    }
                    // Non-transactional records (sequence family) apply unconditionally — a
                    // counter advance is durable the moment it was fsynced, commit or not.
                    if op.is_non_transactional() || committed.contains(&txn) {
                        Self::replay_op(&mut cat, &mut seqs, &self.store, &op)?;
                    }
                },
                _ => {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "nusadb-btree: unexpected record shape in the engine WAL",
                    )));
                },
            }
        }
        drop(seqs);
        {
            let mut txns = self.txns.lock().map_err(|_| poisoned())?;
            txns.next_txn_id = txns.next_txn_id.max(max_txn + 1);
        }
        // Every record is applied: the prepared transactions still waiting come back on top of
        // the committed state, as uncommitted versions holding their locks.
        self.restore_prepared(&cat, waiting)?;
        drop(cat);
        Ok(())
    }

    #[allow(
        clippy::too_many_lines,
        reason = "a flat one-arm-per-op replay dispatcher; splitting it would only scatter the recovery semantics"
    )]
    fn replay_op(
        cat: &mut Catalog,
        seqs: &mut SeqDomain,
        store: &PagedStore,
        op: &LoggedOp,
    ) -> Result<()> {
        match op {
            LoggedOp::TableRoot {
                table,
                root,
                next_row_id,
            } => {
                cat.pending_roots.insert(*table, (*root, *next_row_id));
            },
            LoggedOp::CreateTable { txn: _, table, def } => {
                // A physical image names the table's root; its pages are already in the store.
                let (tree, next_row_id) = match cat.pending_roots.remove(table) {
                    Some((root, next_row_id)) => (
                        ClusteredTree::open(store, nusadb_core::PageId(root)),
                        next_row_id,
                    ),
                    None => (ClusteredTree::create(store)?, 0),
                };
                let schema = TableSchema {
                    id: TableId(*table),
                    schema: def.schema.clone(),
                    name: def.name.clone(),
                    columns: def.columns.clone(),
                };
                cat.by_name
                    .insert((def.schema.clone(), def.name.clone()), *table);
                cat.tables.insert(
                    *table,
                    TableState {
                        schema: schema.clone(),
                        root: AtomicU64::new(tree.root().0),
                        approx_rows: AtomicU64::new(TableState::APPROX_UNINIT),
                        churn_since_analyze: AtomicU64::new(0),
                        purge_gen: AtomicU64::new(0),
                        purge_clean_gen: AtomicU64::new(u64::MAX),
                        write: Mutex::new(TableWrite { next_row_id }),
                        schema_version: 0,
                        schema_history: std::iter::once((0, schema)).collect(),
                    },
                );
                cat.next_table_id = cat.next_table_id.max(*table + 1);
            },
            LoggedOp::DropTable { txn: _, table } => {
                if let Some(state) = cat.tables.remove(table) {
                    let root = state.root_id();
                    cat.by_name
                        .remove(&(state.schema.schema.clone(), state.schema.name));
                    // Mid-recovery there are no live views: the rebuilt tree can be freed at
                    // once instead of queueing for purge.
                    let tree = ClusteredTree::open(store, root);
                    for page in tree.pages()? {
                        store.deallocate_page(page)?;
                    }
                }
            },
            LoggedOp::Insert {
                txn,
                table,
                row_id,
                tuple,
            } => {
                if let Some(t) = cat.tables.get_mut(table) {
                    let value = mvcc::encode_row(RowMeta::fresh(*txn), tuple);
                    let mut tree = ClusteredTree::open(store, t.root_id());
                    tree.insert(*row_id, &value)?;
                    t.set_root(tree.root());
                    t.rows_changed();
                    let w = t.write.get_mut().map_err(|_| poisoned())?;
                    w.next_row_id = w.next_row_id.max(*row_id + 1);
                }
            },
            LoggedOp::InsertBatch {
                txn,
                table,
                first_row_id,
                tuples,
            } => {
                if let Some(t) = cat.tables.get_mut(table) {
                    // Corrupt-input arithmetic guard: a first_row_id near the top of the range
                    // with a large count must end replay loudly, not wrap.
                    let end = first_row_id
                        .checked_add(tuples.len() as u64)
                        .ok_or_else(|| {
                            Error::Io(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "nusadb-btree: insert-batch record's row-id range overflows",
                            ))
                        })?;
                    let mut tree = ClusteredTree::open(store, t.root_id());
                    for (i, tuple) in tuples.iter().enumerate() {
                        let value = mvcc::encode_row(RowMeta::fresh(*txn), tuple);
                        tree.insert(first_row_id + i as u64, &value)?;
                    }
                    t.set_root(tree.root());
                    t.rows_changed();
                    let w = t.write.get_mut().map_err(|_| poisoned())?;
                    w.next_row_id = w.next_row_id.max(end);
                }
            },
            LoggedOp::Update {
                txn,
                table,
                row_id,
                tuple,
            } => {
                if let Some(t) = cat.tables.get_mut(table) {
                    let value = mvcc::encode_row(RowMeta::fresh(*txn), tuple);
                    let mut tree = ClusteredTree::open(store, t.root_id());
                    // Upsert: a savepoint-compensation Update may follow a logged Delete. Recovery
                    // has no readers, so a chain the update retires is freed at once.
                    if tree.get_stored(*row_id)?.is_some() {
                        for page in tree.update(*row_id, &value)?.0 {
                            store.deallocate_page(page)?;
                        }
                    } else {
                        tree.insert(*row_id, &value)?;
                        let w = t.write.get_mut().map_err(|_| poisoned())?;
                        w.next_row_id = w.next_row_id.max(*row_id + 1);
                    }
                    t.set_root(tree.root());
                    t.rows_changed();
                }
            },
            LoggedOp::Delete {
                txn: _,
                table,
                row_id,
            } => {
                if let Some(t) = cat.tables.get_mut(table) {
                    let tree = ClusteredTree::open(store, t.root_id());
                    // Tolerant: a compensation Delete may target an already-absent row.
                    if let Some(retired) = tree.delete(*row_id)? {
                        for page in retired.0 {
                            store.deallocate_page(page)?;
                        }
                    }
                    t.set_root(tree.root());
                    t.rows_changed();
                }
            },
            LoggedOp::IndexRoot {
                index,
                root,
                alive_root,
            } => {
                cat.pending_index_roots.insert(*index, (*root, *alive_root));
            },
            LoggedOp::CreateIndex { txn: _, index, def } => {
                // A physical image names the index's trees; their pages are already in the store.
                let data = match cat.pending_index_roots.remove(index) {
                    Some((root, alive_root)) => {
                        IndexData::open(nusadb_core::PageId(root), nusadb_core::PageId(alive_root))
                    },
                    None => IndexData::create(store)?,
                };
                let key = cat.index_name_key(def);
                cat.idx_by_name.insert(key, *index);
                if let Some(old) = cat.indexes.insert(
                    *index,
                    IndexState {
                        def: def.clone(),
                        complete: true,
                        data: Arc::new(RwLock::new(data)),
                    },
                ) {
                    // A re-created id replaces what an earlier record built: its pages go.
                    free_index_pages(store, &old)?;
                }
                cat.next_index_id = cat.next_index_id.max(*index + 1);
            },
            LoggedOp::DropIndex { txn: _, index } => {
                if let Some(state) = cat.indexes.remove(index) {
                    cat.forget_index_name(*index);
                    // Recovery has no readers: the dropped index's pages are free at once.
                    free_index_pages(store, &state)?;
                }
            },
            LoggedOp::FreeAtOpen { pages } => {
                // Pages a temporary object held, or a tree or chain still queued for purge, when
                // the image was taken: no durable object names them, so they are free from the
                // start.
                for &page in pages {
                    store.deallocate_page(nusadb_core::PageId(page))?;
                }
            },
            LoggedOp::IndexImageEntry {
                txn,
                index,
                row_id,
                key,
            } => {
                if let Some(idx) = cat.indexes.get_mut(index) {
                    idx.data
                        .write()
                        .map_err(|_| poisoned())?
                        .restore_image_entry(key, *row_id, *txn);
                }
            },
            LoggedOp::IndexInsert {
                txn,
                index,
                row_id,
                key,
            } => {
                // The shared apply path re-derives the same dead-stamp the live insert placed,
                // so recovery converges without stamps ever entering the log.
                if let Some(idx) = cat.indexes.get_mut(index) {
                    idx.data
                        .write()
                        .map_err(|_| poisoned())?
                        .apply_insert(store, key, *row_id, *txn)?;
                }
            },
            LoggedOp::IndexDelete {
                txn: _,
                index,
                row_id,
                key,
            } => {
                // Tolerant: a compensation delete may target an already-absent entry.
                if let Some(idx) = cat.indexes.get_mut(index) {
                    idx.data
                        .write()
                        .map_err(|_| poisoned())?
                        .apply_delete(store, key, *row_id)?;
                }
            },
            LoggedOp::IndexUnstamp {
                txn,
                index,
                row_id,
                key,
            } => {
                if let Some(idx) = cat.indexes.get_mut(index) {
                    idx.data
                        .write()
                        .map_err(|_| poisoned())?
                        .apply_unstamp(store, key, *row_id, *txn)?;
                }
            },
            LoggedOp::AddUnique {
                txn: _,
                table,
                index,
                name,
                columns,
                primary,
                nulls_not_distinct,
            } => {
                cat.constraints
                    .entry(*table)
                    .or_default()
                    .push(UniqueState {
                        name: name.clone(),
                        columns: columns.clone(),
                        primary: *primary,
                        index: *index,
                        nulls_not_distinct: *nulls_not_distinct,
                    });
                // The constraint names its index id even when an earlier release dropped that
                // index: the id is never handed out again.
                cat.next_index_id = cat.next_index_id.max(*index + 1);
            },
            LoggedOp::AddCheck {
                txn: _,
                table,
                name,
                expr,
            } => {
                cat.checks.entry(*table).or_default().push(CheckState {
                    name: name.clone(),
                    expr: expr.clone(),
                });
            },
            LoggedOp::AddFk {
                txn: _,
                name,
                child_table,
                child_columns,
                parent_table,
                parent_index,
                child_index,
                on_delete,
                on_update,
            } => {
                cat.foreign_keys.insert(
                    name.clone(),
                    FkState {
                        name: name.clone(),
                        child_table: *child_table,
                        child_columns: child_columns.clone(),
                        parent_table: *parent_table,
                        parent_index: *parent_index,
                        child_index: *child_index,
                        on_delete: *on_delete,
                        on_update: *on_update,
                    },
                );
                // As for a key constraint: ids the foreign key names are never handed out again.
                cat.next_index_id = cat
                    .next_index_id
                    .max(*child_index + 1)
                    .max(*parent_index + 1);
            },
            LoggedOp::DropConstraint {
                txn: _,
                table,
                name,
            } => {
                // Whichever kind carries the name; the backing index's own DropIndex record
                // follows separately in the log. Tolerant of an already-absent name.
                if let Some(list) = cat.checks.get_mut(table) {
                    list.retain(|c| &c.name != name);
                }
                if let Some(list) = cat.constraints.get_mut(table) {
                    list.retain(|c| &c.name != name);
                }
                if cat
                    .foreign_keys
                    .get(name)
                    .is_some_and(|fk| fk.child_table == *table)
                {
                    cat.foreign_keys.remove(name);
                }
            },
            LoggedOp::SetStats {
                txn: _,
                table,
                stats,
            } => {
                cat.stats.insert(*table, stats.clone());
            },
            LoggedOp::ClearStats { txn: _, table } => {
                cat.stats.remove(table);
            },
            LoggedOp::SeqCreate { id, def } => {
                // The name stays with a sequence that still holds it: a create by a transaction
                // that had dropped the holder and then rolled back must not take it over.
                seqs.claim_name(&def.name, *id);
                seqs.sequences.insert(
                    *id,
                    SequenceState {
                        def: def.clone(),
                        current: None,
                        reserved: None,
                    },
                );
                seqs.next_sequence_id = seqs.next_sequence_id.max(*id + 1);
            },
            LoggedOp::SeqDrop { id, .. } => {
                if let Some(seq) = seqs.sequences.remove(id) {
                    seqs.release_name(&seq.def.name, *id);
                }
            },
            LoggedOp::SeqSet { id, value } => {
                if let Some(seq) = seqs.sequences.get_mut(id) {
                    seq.current = Some(*value);
                }
            },
            LoggedOp::SeqAlter { id, def, current } => {
                // Replace the definition, and reposition the counter when the ALTER carried a
                // `RESTART` (`current` is `Some`). The name never changes under ALTER, so
                // `seq_by_name` needs no update.
                if let Some(seq) = seqs.sequences.get_mut(id) {
                    seq.def = def.clone();
                    if let Some(c) = current {
                        seq.current = Some(*c);
                    }
                }
            },
            LoggedOp::AlterSchema {
                txn: _,
                table,
                version,
                def,
            } => {
                if let Some(t) = cat.tables.get_mut(table) {
                    let previous_name = t.schema.name.clone();
                    let previous_schema = t.schema.schema.clone();
                    let new_schema = TableSchema {
                        id: TableId(*table),
                        schema: def.schema.clone(),
                        name: def.name.clone(),
                        columns: def.columns.clone(),
                    };
                    // Reflect a rename in the by-name index.
                    if previous_name != def.name || previous_schema != def.schema {
                        cat.by_name.remove(&(previous_schema, previous_name));
                        cat.by_name
                            .insert((def.schema.clone(), def.name.clone()), *table);
                    }
                    if let Some(t) = cat.tables.get_mut(table) {
                        t.schema = new_schema.clone();
                        t.schema_version = *version;
                        t.schema_history.insert(*version, new_schema);
                        // A savepoint-compensation record reverts to a LOWER version; drop the
                        // now-orphaned higher-version entries so `schema_history` matches the
                        // live (undo_ops) path exactly (versions are monotonic forward, so this
                        // only ever prunes on a revert, never a legitimate forward alter).
                        t.schema_history.retain(|&v, _| v <= *version);
                    }
                }
            },
            LoggedOp::SchemaCreate { txn: _, id, name } => {
                cat.ns_by_name.insert(name.clone(), *id);
                cat.namespaces.insert(*id, name.clone());
                cat.next_namespace_id = cat.next_namespace_id.max(*id + 1);
            },
            LoggedOp::SchemaDrop { txn: _, id, name } => {
                cat.namespaces.remove(id);
                cat.ns_by_name.remove(name);
            },
            // The bounds of a prepared transaction's records: `replay` reads them itself.
            LoggedOp::PrepareBegin { .. } | LoggedOp::Prepare { .. } => {},
        }
        Ok(())
    }

    /// Append `record` to the durable log (no fsync — the commit marker's fsync is the
    /// durability point). A no-op for the in-memory engine.
    ///
    /// Called after the in-memory apply, whose undo entry is already pushed — so if the append
    /// fails, the mutating call errors out with the transaction effectively abort-only: a
    /// `rollback` reverts the applied change and memory/log converge again.
    fn log(&self, record: &WalRecord) -> Result<()> {
        // A standby's log holds the primary's records at the primary's positions and nothing
        // else: a record of its own would shift the position the next shipped segment is
        // judged against, and its transaction id lies in the primary's future. Every write
        // fails here, at its log step, before the in-memory change can be kept.
        if self.is_standby() {
            return Err(Error::ReadOnly(
                "this server is a standby; writes are refused until it is promoted".to_owned(),
            ));
        }
        if let Some(wal) = &self.wal {
            let mut wal = wal.lock().map_err(|_| poisoned())?;
            wal.writer.append(record)?;
        }
        Ok(())
    }

    /// Append `records` in order under one acquisition of the log lock: what a loop of
    /// [`log`](Self::log) calls appends, for one lock round trip.
    fn log_records(&self, records: &[WalRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        if self.is_standby() {
            return Err(Error::ReadOnly(
                "this server is a standby; writes are refused until it is promoted".to_owned(),
            ));
        }
        if let Some(wal) = &self.wal {
            let mut wal = wal.lock().map_err(|_| poisoned())?;
            for record in records {
                wal.writer.append(record)?;
            }
        }
        Ok(())
    }

    /// Log a catalog/data operation, SKIPPING it when it belongs to a non-durable (temp) object —
    /// the single durability gate for every op-time WAL write, so no call site can forget it. The
    /// durability of `op` is derived from the object it names using `cat` (the caller's held catalog
    /// guard): a table op by its table, an index op by its index's table, a schema op by its
    /// namespace; the sequence family is always durable (it is non-transactional). Drop ops must be
    /// logged BEFORE the object is removed from `cat`, so its durability is still resolvable here.
    fn log_op(&self, cat: &Catalog, op: &LoggedOp) -> Result<()> {
        let durable = match op {
            LoggedOp::Insert { table, .. }
            | LoggedOp::InsertBatch { table, .. }
            | LoggedOp::Update { table, .. }
            | LoggedOp::Delete { table, .. }
            | LoggedOp::CreateTable { table, .. }
            | LoggedOp::DropTable { table, .. }
            | LoggedOp::AlterSchema { table, .. }
            | LoggedOp::SetStats { table, .. }
            | LoggedOp::ClearStats { table, .. }
            | LoggedOp::AddUnique { table, .. }
            | LoggedOp::AddCheck { table, .. }
            | LoggedOp::DropConstraint { table, .. } => cat.table_is_durable(*table),
            LoggedOp::AddFk { child_table, .. } => cat.table_is_durable(*child_table),
            LoggedOp::CreateIndex { def, .. } => cat.table_is_durable(def.table.0),
            LoggedOp::DropIndex { index, .. }
            | LoggedOp::IndexInsert { index, .. }
            | LoggedOp::IndexDelete { index, .. }
            | LoggedOp::IndexUnstamp { index, .. }
            | LoggedOp::IndexImageEntry { index, .. }
            | LoggedOp::IndexRoot { index, .. } => cat.index_is_durable(*index),
            LoggedOp::SchemaCreate { id, .. } | LoggedOp::SchemaDrop { id, .. } => {
                cat.ns_is_durable(*id)
            },
            // The sequence family is non-transactional and always durable; the image-only
            // records never reach the live log but are durable by definition.
            LoggedOp::SeqCreate { .. }
            | LoggedOp::SeqDrop { .. }
            | LoggedOp::SeqSet { .. }
            | LoggedOp::SeqAlter { .. }
            | LoggedOp::TableRoot { .. }
            | LoggedOp::FreeAtOpen { .. }
            | LoggedOp::PrepareBegin { .. }
            | LoggedOp::Prepare { .. } => true,
        };
        if durable {
            self.log(&op.to_record())?;
        }
        Ok(())
    }

    /// End a committed transaction in memory: drop its state, release its locks, leave the
    /// active set (its writes become visible), and bump the data-change version iff it wrote
    /// (a read-only commit leaves the SQL result cache valid). On the durable path this
    /// runs only AFTER the group fsync returned — the durability point precedes visibility.
    ///
    /// Returns the committed transaction's per-table [`CommitDeltas`] (net row change + write churn)
    /// for the caller to fold into the `O(1)` approximate row counters and the auto-analyze churn
    /// tally via [`apply_commit_deltas`] — which the caller does **after** releasing the `txns` lock,
    /// since that update takes the (lower-rank) catalog guard.
    fn finish_commit(
        t: &mut TxnDomain,
        txn: TxnId,
        data_version: &AtomicU64,
        txn_ended: &Condvar,
    ) -> CommitDeltas {
        let mut deltas = CommitDeltas {
            net: HashMap::new(),
            churn: HashMap::new(),
        };
        if let Some(state) = t.txns.remove(&txn.0) {
            t.release_locks(txn.0, &state.locks);
            if !state.undo.is_empty() {
                data_version.fetch_add(1, Ordering::SeqCst);
                deltas = commit_deltas(&state.undo);
            }
        }
        t.active.remove(&txn.0);
        // Only a pausing checkpoint ever waits here; skip the wake on the plain commit path.
        if t.admission_paused > 0 {
            txn_ended.notify_all();
        }
        deltas
    }

    /// Fold a committed transaction's per-table deltas (from [`finish_commit`]) into the `O(1)`
    /// approximate row counters and the auto-analyze churn tallies. Called with the `txns` lock
    /// released; it takes the catalog read guard (a lower lock rank) and only nudges already-live
    /// counters.
    fn apply_commit_deltas(&self, deltas: &CommitDeltas) -> Result<()> {
        if deltas.net.is_empty() && deltas.churn.is_empty() {
            return Ok(());
        }
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        for (&table, &delta) in &deltas.net {
            if let Some(state) = cat.tables.get(&table) {
                state.add_approx_delta(delta);
            }
        }
        for (&table, &ops) in &deltas.churn {
            if let Some(state) = cat.tables.get(&table) {
                state.add_churn(ops);
            }
        }
        Ok(())
    }

    /// Append `record` and fsync immediately — the durability point of a **non-transactional**
    /// op (the sequence family): the record must be durable before its effect can escape (a
    /// `nextval` value handed to a client must never repeat after a crash). A no-op for the
    /// in-memory engine.
    fn log_durable(&self, record: &WalRecord) -> Result<()> {
        self.log(record)?;
        self.sync_log()
    }

    /// The group leader's flush: write the buffer to the file under the wal lock, note the tail
    /// LSN it covers, then `fsync` on a cloned handle WITHOUT the lock — so stagers keep
    /// appending (and queueing behind the next leader) while the fsync runs. Returns the highest
    /// LSN made durable.
    #[cfg_attr(
        not(feature = "dst-fault"),
        expect(
            clippy::unused_self,
            reason = "`self` carries the dst-fault injection flag; without the feature the \
                      receiver is unused but the signature must not flip-flop on a cfg"
        )
    )]
    fn flush_and_sync(&self, wal: &Mutex<Wal>) -> std::io::Result<u64> {
        let (tail, sync) = {
            let mut wal = wal
                .lock()
                .map_err(|_| std::io::Error::other("engine WAL lock poisoned"))?;
            wal.writer
                .flush()
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            (
                wal.writer.next_lsn().0.saturating_sub(1),
                Arc::clone(&wal.sync),
            )
        };
        // DST fault point: fail AFTER the flush above so the record is in the file (and can
        // therefore "resurrect" on restart) while the durability report says failure — the
        // exact fsyncgate shape the commit fail-stop exists for.
        #[cfg(feature = "dst-fault")]
        if self.dst_fail_next_fsync.swap(false, Ordering::SeqCst) {
            return Err(std::io::Error::other(
                "dst-fault: injected commit-fsync failure",
            ));
        }
        sync.sync_data()?;
        Ok(tail)
    }

    /// Make everything appended so far durable — through the group coordinator, so a burst of
    /// non-transactional durability points (`nextval` under load) shares fsyncs with commits.
    fn sync_log(&self) -> Result<()> {
        let Some(wal) = &self.wal else {
            return Ok(());
        };
        // Reading the tail AFTER our caller's append means `seq` covers it; a concurrent later
        // append only raises the bar (over-waiting is harmless).
        let seq = {
            let wal = wal.lock().map_err(|_| poisoned())?;
            wal.writer.next_lsn().0.saturating_sub(1)
        };
        self.group.commit(seq, || self.flush_and_sync(wal))?;
        Ok(())
    }

    /// Log the compensation operations for a partial rollback: the logical inverses of the
    /// undone writes, so replay converges to the post-rollback state even though the earlier
    /// op records stay in the log.
    #[allow(
        clippy::too_many_lines,
        reason = "a flat one-arm-per-undo-op inverse table; splitting it would scatter the compensation semantics"
    )]
    fn log_compensations(&self, cat: &Catalog, txn: TxnId, undone: &UndoLog) -> Result<()> {
        if self.wal.is_none() {
            return Ok(());
        }
        // Newest-first replay order mirrors the in-memory undo.
        for op in undone.iter().rev() {
            let comps: Vec<LoggedOp> = match op {
                UndoOp::Inserted { table, row_id } => vec![LoggedOp::Delete {
                    txn: txn.0,
                    table: *table,
                    row_id: *row_id,
                }],
                UndoOp::Updated {
                    table, row_id, old, ..
                }
                | UndoOp::Deleted { table, row_id, old } => {
                    let (meta, tuple) =
                        mvcc::decode_row(old).ok_or_else(|| corrupt_row(*row_id))?;
                    if meta.xmax == mvcc::NO_XMAX {
                        vec![LoggedOp::Update {
                            txn: txn.0,
                            table: *table,
                            row_id: *row_id,
                            tuple: tuple.to_vec(),
                        }]
                    } else {
                        // The restored state was already a deleted row.
                        vec![LoggedOp::Delete {
                            txn: txn.0,
                            table: *table,
                            row_id: *row_id,
                        }]
                    }
                },
                // DDL compensation: recreate/drop mirrors of the undone catalog ops.
                UndoOp::CreatedTable { table } => vec![LoggedOp::DropTable {
                    txn: txn.0,
                    table: *table,
                }],
                UndoOp::DroppedTable { table, state } => {
                    // Replay's DropTable discards the rows, so the compensating CreateTable
                    // alone would resurrect the table EMPTY — every live row must be re-logged
                    // too (rows only chain-visible to old snapshots are skipped: post-recovery
                    // there are no old snapshots).
                    let mut comps = vec![LoggedOp::CreateTable {
                        txn: txn.0,
                        table: *table,
                        def: TableDef {
                            schema: state.schema.schema.clone(),
                            name: state.schema.name.clone(),
                            columns: state.schema.columns.clone(),
                        },
                    }];
                    let tree = ClusteredTree::open(&*self.store, state.root_id());
                    for (row_id, value) in tree.scan()? {
                        let (meta, tuple) =
                            mvcc::decode_row(&value).ok_or_else(|| corrupt_row(row_id))?;
                        if meta.xmax == mvcc::NO_XMAX {
                            comps.push(LoggedOp::Insert {
                                txn: txn.0,
                                table: *table,
                                row_id,
                                tuple: tuple.to_vec(),
                            });
                        }
                    }
                    comps
                },
                UndoOp::CreatedIndex { index } => vec![LoggedOp::DropIndex {
                    txn: txn.0,
                    index: *index,
                }],
                UndoOp::DroppedIndex { index, state } => {
                    // Same shape as DroppedTable: the definition alone replays empty, so every
                    // entry is re-logged with it. Dead entries go first and each row's alive
                    // entry last, so replaying the shared insert path leaves the same entry
                    // alive (stamp identities differ, but every stamp is committed by the time
                    // these compensations apply, so visibility is identical). A dead-only chain
                    // (reachable only through the raw `index_delete` treaty call) restores with
                    // its newest dead entry alive — the base-row hop still filters invisible
                    // rows, so the residue matches the entry's pre-drop reachability.
                    let mut comps = vec![LoggedOp::CreateIndex {
                        txn: txn.0,
                        index: *index,
                        def: state.def.clone(),
                    }];
                    let mut alive_last = Vec::new();
                    let data = state.data.read().map_err(|_| poisoned())?;
                    data.scan(
                        &self.store,
                        Bound::Unbounded,
                        Bound::Unbounded,
                        false,
                        |key, row_id, metas| {
                            // One record per (key, row): post-recovery there are no pinned
                            // pre-drop snapshots, so only the alive range matters — replaying
                            // the insert re-derives an equivalent single range.
                            let op = LoggedOp::IndexInsert {
                                txn: txn.0,
                                index: *index,
                                row_id,
                                key: key.to_vec(),
                            };
                            if metas.iter().any(|m| m.xmax == mvcc::NO_XMAX) {
                                alive_last.push(op);
                            } else {
                                comps.push(op);
                            }
                            Ok(true)
                        },
                    )?;
                    comps.extend(alive_last);
                    comps
                },
                UndoOp::IndexInserted {
                    index,
                    key,
                    row_id,
                    stamped,
                } => {
                    let mut comps = vec![LoggedOp::IndexDelete {
                        txn: txn.0,
                        index: *index,
                        row_id: *row_id,
                        key: key.clone(),
                    }];
                    // The insert dead-stamped the row's previous alive entry; replay must revive
                    // it exactly like the in-memory undo does.
                    if let Some(old_key) = stamped {
                        comps.push(LoggedOp::IndexUnstamp {
                            txn: txn.0,
                            index: *index,
                            row_id: *row_id,
                            key: old_key.clone(),
                        });
                    }
                    comps
                },
                UndoOp::IndexDeleted {
                    index,
                    key,
                    row_id,
                    meta: _,
                } => vec![LoggedOp::IndexInsert {
                    txn: txn.0,
                    index: *index,
                    row_id: *row_id,
                    key: key.clone(),
                }],
                UndoOp::AddedConstraint { table, name } | UndoOp::AddedCheck { table, name } => {
                    vec![LoggedOp::DropConstraint {
                        txn: txn.0,
                        table: *table,
                        name: name.clone(),
                    }]
                },
                UndoOp::DroppedConstraint { table, state } => vec![LoggedOp::AddUnique {
                    txn: txn.0,
                    table: *table,
                    index: state.index,
                    name: state.name.clone(),
                    columns: state.columns.clone(),
                    primary: state.primary,
                    nulls_not_distinct: state.nulls_not_distinct,
                }],
                UndoOp::DroppedCheck { table, state } => vec![LoggedOp::AddCheck {
                    txn: txn.0,
                    table: *table,
                    name: state.name.clone(),
                    expr: state.expr.clone(),
                }],
                UndoOp::AddedForeignKey { name, child_table } => {
                    vec![LoggedOp::DropConstraint {
                        txn: txn.0,
                        table: *child_table,
                        name: name.clone(),
                    }]
                },
                UndoOp::DroppedForeignKey { state } => vec![LoggedOp::AddFk {
                    txn: txn.0,
                    name: state.name.clone(),
                    child_table: state.child_table,
                    child_columns: state.child_columns.clone(),
                    parent_table: state.parent_table,
                    parent_index: state.parent_index,
                    child_index: state.child_index,
                    on_delete: state.on_delete,
                    on_update: state.on_update,
                }],
                UndoOp::AnalyzedTable { table, previous } => previous.as_ref().map_or_else(
                    || {
                        vec![LoggedOp::ClearStats {
                            txn: txn.0,
                            table: *table,
                        }]
                    },
                    |prev| {
                        vec![LoggedOp::SetStats {
                            txn: txn.0,
                            table: *table,
                            stats: (**prev).clone(),
                        }]
                    },
                ),
                // A SeqCreate record replays unconditionally, so the undone create must be
                // neutralized in the log too.
                UndoOp::CreatedSequence { id, .. } => vec![LoggedOp::SeqDrop { txn: 0, id: *id }],
                // The drop replays only if the transaction commits, and it still may: put the
                // sequence back after it in the log, counter included. The re-create replays
                // unconditionally, so the sequence is there after recovery whether or not the
                // transaction commits.
                UndoOp::DroppedSequence { id, state } => {
                    let mut ops = vec![LoggedOp::SeqCreate {
                        id: *id,
                        def: state.def.clone(),
                    }];
                    if let Some(value) = state.reserved.or(state.current) {
                        ops.push(LoggedOp::SeqSet { id: *id, value });
                    }
                    ops
                },
                // Re-establish the pre-alter schema (the earlier AlterSchema record stays in the
                // log; this reverts it on replay).
                UndoOp::AlteredSchema {
                    table,
                    previous,
                    previous_version,
                    ..
                } => vec![LoggedOp::AlterSchema {
                    txn: txn.0,
                    table: *table,
                    version: *previous_version,
                    def: TableDef {
                        schema: previous.schema.clone(),
                        name: previous.name.clone(),
                        columns: previous.columns.clone(),
                    },
                }],
                UndoOp::CreatedSchema { id, name } => vec![LoggedOp::SchemaDrop {
                    txn: txn.0,
                    id: *id,
                    name: name.clone(),
                }],
                UndoOp::DroppedSchema { id, name } => vec![LoggedOp::SchemaCreate {
                    txn: txn.0,
                    id: *id,
                    name: name.clone(),
                }],
            };
            // A compensation for a non-durable (temp) object is skipped: its original op was never
            // logged, so there is nothing to neutralize (and nothing must reach the WAL).
            for comp in comps {
                self.log_op(cat, &comp)?;
            }
        }
        // A neutralizing SeqDrop must be as durable as the SeqCreate it erases (both replay
        // unconditionally): fsync when the undone tail contained one.
        if undone
            .iter()
            .any(|op| matches!(op, UndoOp::CreatedSequence { .. }))
        {
            self.sync_log()?;
        }
        Ok(())
    }
}

/// A table's name for a message: `schema.name`, or the bare name in `public`; `#id` if unknown.
fn table_label(cat: &Catalog, table: u64) -> String {
    cat.tables.get(&table).map_or_else(
        || format!("#{table}"),
        |t| {
            if t.schema.schema == nusadb_core::PUBLIC_SCHEMA {
                t.schema.name.clone()
            } else {
                format!("{}.{}", t.schema.schema, t.schema.name)
            }
        },
    )
}

/// Encode a row-id as the treaty's [`Tid`]: the id *is* the address (ADR 008 §D1 · stable across
/// splits/merges by construction; nothing in the treaty makes a `Tid` physical).
const fn tid_of(row_id: u64) -> Tid {
    Tid {
        page: nusadb_core::PageId(row_id),
        slot: SlotIdx(0),
    }
}

/// The row-id a treaty [`Tid`] addresses (inverse of [`tid_of`]).
const fn row_id_of(tid: Tid) -> u64 {
    tid.page.0
}

const fn unknown_txn(txn: TxnId) -> Error {
    Error::UnknownTransaction { txn }
}

/// The constraints declared on `table` in the live catalog. A primary key, unique or foreign key
/// constraint reports the index it holds, or no index when its own is gone (see [`key_index`]).
fn constraints_of(cat: &Catalog, table: TableId) -> Vec<Constraint> {
    let mut out: Vec<Constraint> = cat.constraints.get(&table.0).map_or_else(Vec::new, |cs| {
        cs.iter()
            .map(|c| Constraint {
                name: c.name.clone(),
                table,
                columns: c.columns.clone(),
                kind: if c.primary {
                    ConstraintKind::PrimaryKey
                } else {
                    ConstraintKind::Unique
                },
                index: key_index(cat, table.0, c).map(IndexId),
                expr: None,
                nulls_not_distinct: c.nulls_not_distinct,
            })
            .collect()
    });
    for fk in cat
        .foreign_keys
        .values()
        .filter(|f| f.child_table == table.0)
    {
        out.push(Constraint {
            name: fk.name.clone(),
            table,
            columns: fk.child_columns.clone(),
            kind: ConstraintKind::ForeignKey,
            index: fk_index(cat, fk).map(IndexId),
            expr: None,
            nulls_not_distinct: false,
        });
    }
    if let Some(cs) = cat.checks.get(&table.0) {
        for c in cs {
            out.push(Constraint {
                name: c.name.clone(),
                table,
                columns: Vec::new(),
                kind: ConstraintKind::Check,
                index: None,
                expr: Some(c.expr.clone()),
                nulls_not_distinct: false,
            });
        }
    }
    out
}

/// The foreign keys whose child or parent is `table` in the live catalog.
fn foreign_keys_of(cat: &Catalog, table: TableId) -> Vec<ForeignKeyDef> {
    cat.foreign_keys
        .values()
        .filter(|f| f.child_table == table.0 || f.parent_table == table.0)
        .map(|f| {
            // Report the columns of the actual referenced key (which may be a non-PK
            // UNIQUE), resolved through the parent's backing index.
            let parent_columns = referenced_key(cat, f)
                .map(|c| c.columns.clone())
                .unwrap_or_default();
            ForeignKeyDef {
                name: f.name.clone(),
                child_table: TableId(f.child_table),
                child_columns: f.child_columns.clone(),
                parent_table: TableId(f.parent_table),
                parent_columns,
                on_delete: f.on_delete,
                on_update: f.on_update,
            }
        })
        .collect()
}

fn table_not_found(table: TableId) -> Error {
    Error::TableNotFound {
        name: format!("table id {}", table.0),
    }
}

/// A Tid that addresses no live row (deleted or never existed) — loud, the same contract the predecessor engine's
/// missing-version error.
fn tuple_not_found(tid: Tid) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("nusadb-btree: no row at tid {tid:?}"),
    ))
}

fn constraint_not_found(table: TableId, name: &str) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!(
            "nusadb-btree: no constraint named {name} on table {}",
            table.0
        ),
    ))
}

fn fk_not_found(name: &str) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("nusadb-btree: no foreign key named {name}"),
    ))
}

/// Whether `def` is the index a constraint named `name` on table `table` was declared over: under
/// the constraint's name, on its table, over exactly `columns` in order, holding every row (no
/// predicate, no expression, no included column) and unique when `unique`. A database written by
/// an earlier release may hold a constraint whose index is gone and whose id another index has
/// taken since; that index is not the constraint's.
fn declared_over(def: &IndexDef, name: &str, table: u64, columns: &[String], unique: bool) -> bool {
    def.name == name
        && def.table.0 == table
        && def.columns == columns
        && def.unique == unique
        && def.key_exprs.is_empty()
        && def.predicate.is_none()
        && def.include.is_empty()
        && def.kind == IndexKind::BTree
}

/// The index primary key or unique constraint `c` of `table` holds: the one it names, when that
/// index is its own (see [`declared_over`]).
fn key_index(cat: &Catalog, table: u64, c: &UniqueState) -> Option<u64> {
    cat.indexes
        .get(&c.index)
        .filter(|i| declared_over(&i.def, &c.name, table, &c.columns, true))
        .map(|_| c.index)
}

/// The child-side index foreign key `fk` holds: the one it names, when that index is its own (see
/// [`declared_over`]).
fn fk_index(cat: &Catalog, fk: &FkState) -> Option<u64> {
    cat.indexes
        .get(&fk.child_index)
        .filter(|i| declared_over(&i.def, &fk.name, fk.child_table, &fk.child_columns, false))
        .map(|_| fk.child_index)
}

/// The name of `index` and of the constraint that holds it: the primary key or unique constraint
/// it backs, or the foreign key whose child side it indexes. `None` for any other index.
fn constraint_holding(cat: &Catalog, index: u64) -> Option<(&str, &str)> {
    let state = cat.indexes.get(&index)?;
    let table = state.def.table.0;
    let holder = cat
        .constraints
        .get(&table)
        .and_then(|list| {
            list.iter()
                .find(|c| key_index(cat, table, c) == Some(index))
        })
        .map(|c| c.name.as_str())
        .or_else(|| {
            cat.foreign_keys
                .values()
                .find(|f| f.child_table == table && fk_index(cat, f) == Some(index))
                .map(|f| f.name.as_str())
        })?;
    Some((state.def.name.as_str(), holder))
}

/// The key constraint of `parent_table` foreign key `fk` references: the first declared there over
/// the index id the foreign key names (a constraint declared later can only have taken that id
/// after an earlier release dropped the index).
fn referenced_key<'c>(cat: &'c Catalog, fk: &FkState) -> Option<&'c UniqueState> {
    cat.constraints
        .get(&fk.parent_table)
        .and_then(|cs| cs.iter().find(|c| c.index == fk.parent_index))
}

fn index_not_found(index: IndexId) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("nusadb-btree: no index with id {}", index.0),
    ))
}

/// Whether an index range can hold no key at all: its lower bound lies past its upper bound, or
/// the two meet on a key one side excludes. `BTreeMap::range` panics on such a range, and a
/// predicate such as `k > 500 AND k < 100` spells one legitimately, so it is answered empty.
fn index_range_is_empty(lo: &Bound<Vec<u8>>, hi: &Bound<Vec<u8>>) -> bool {
    match (lo, hi) {
        (Bound::Included(l), Bound::Included(h)) => l > h,
        (Bound::Included(l) | Bound::Excluded(l), Bound::Excluded(h))
        | (Bound::Excluded(l), Bound::Included(h)) => l >= h,
        _ => false,
    }
}

/// Borrow a `Bound<Vec<u8>>` as a `Bound<&[u8]>` for `BTreeMap::range`.
const fn as_slice_bound(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match b {
        Bound::Included(v) => Bound::Included(v.as_slice()),
        Bound::Excluded(v) => Bound::Excluded(v.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// The engine-level bound: a user tuple must leave room for the MVCC header in one leaf.
fn tuple_too_large(len: usize) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "nusadb-btree: tuple of {len} bytes exceeds the maximum row size of {MAX_USER_TUPLE} \
             bytes"
        ),
    ))
}

/// The per-table maintenance a committed transaction implies, read once from its undo log.
struct CommitDeltas {
    /// Net live-row change (`inserted − deleted`) → the `O(1)` approximate row counters
    /// ([`TableState::add_approx_delta`]). An update or an insert+delete of the same row nets to zero.
    net: HashMap<u64, i64>,
    /// Absolute write churn (`inserts + updates + deletes`) → the auto-analyze staleness tally
    /// ([`TableState::add_churn`]). Every row op counts, including updates and both halves of an
    /// insert+delete, because heavy churn ages statistics even when the row count is unchanged.
    churn: HashMap<u64, u64>,
}

/// Compute a committed transaction's per-table [`CommitDeltas`] from its undo log in one pass: an
/// `Inserted` is `+1` net and `+1` churn, a `Deleted` is `−1` net and `+1` churn, an `Updated` is
/// `0` net and `+1` churn, and every other op (index, DDL, sequence) touches neither.
fn commit_deltas(undo: &UndoLog) -> CommitDeltas {
    let mut net: HashMap<u64, i64> = HashMap::new();
    let mut churn: HashMap<u64, u64> = HashMap::new();
    for op in undo.iter() {
        match op {
            UndoOp::Inserted { table, .. } => {
                *net.entry(*table).or_default() += 1;
                *churn.entry(*table).or_default() += 1;
            },
            UndoOp::Deleted { table, .. } => {
                *net.entry(*table).or_default() -= 1;
                *churn.entry(*table).or_default() += 1;
            },
            UndoOp::Updated { table, .. } => *churn.entry(*table).or_default() += 1,
            _ => {},
        }
    }
    CommitDeltas { net, churn }
}

/// The loud error a transaction hits when its uncommitted row writes exceed the configured
/// per-transaction memory ceiling — so it aborts instead of exhausting process memory.
fn txn_memory_exceeded(limit: u64, attempted: u64) -> Error {
    Error::OutOfMemory(format!(
        "transaction exceeded its write-memory limit of {limit} bytes (needed {attempted}); \
         split it into smaller transactions or raise the limit"
    ))
}

/// The loud error an `insert` hits when what the engine cannot evict has grown to the configured
/// global resident-memory ceiling, so the write aborts gracefully instead of growing until the
/// OS kills the server. `DELETE`/`TRUNCATE` stay available to free space. `pages_counted` says
/// whether changed pages count (they do only when they cannot spill); only then can a
/// checkpoint lower the figure.
fn resident_memory_exceeded(limit: u64, resident: u64, pages_counted: bool) -> Error {
    if pages_counted {
        return Error::OutOfMemory(format!(
            "the engine reached its resident-memory limit of {limit} bytes ({resident} bytes \
             held: pages changed since the last checkpoint plus index entries); let a checkpoint \
             run, free rows (DELETE/TRUNCATE), raise the limit, or use a larger host"
        ));
    }
    Error::OutOfMemory(format!(
        "the engine reached its resident-memory limit of {limit} bytes ({resident} bytes held by \
         index entries); free rows (DELETE/TRUNCATE), drop indexes that are not needed, raise the \
         limit, or use a larger host"
    ))
}

/// A leaf value that does not carry a decodable MVCC header — corruption-class, loud.
fn corrupt_row(row_id: u64) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("nusadb-btree: row {row_id} has no decodable version header"),
    ))
}

/// Whether inserts into `index` (defined by `def`) run the byte-level uniqueness check. A
/// **constraint-backing** index is exempted (a deliberate layering choice): PRIMARY KEY / UNIQUE
/// semantics are owned by the SQL layer's scan-based checks + key locks (NULL keys never
/// conflict; a statement may pass through a transient duplicate), so backing entries are
/// maintained purely as a lookup structure.
fn checks_uniqueness(cat: &Catalog, index: u64, def: &IndexDef) -> bool {
    let table = def.table.0;
    let backing = cat.constraints.get(&table).is_some_and(|cs| {
        cs.iter()
            .any(|c| c.index == index && key_index(cat, table, c).is_some())
    });
    def.unique && !backing
}

/// The rows other than `row_id` that a unique index still maps `key` to with an alive range: the
/// rows a new entry for `key` may conflict with. A dead-stamped range belongs to a superseded
/// version of its row (the row has since moved to another key), so it never conflicts. Called
/// under the index write latch.
fn unique_candidates(
    store: &PagedStore,
    data: &IndexData,
    key: &[u8],
    row_id: u64,
) -> Result<Vec<u64>> {
    Ok(data
        .rows_for(store, key)?
        .into_iter()
        .filter(|(r, metas)| *r != row_id && metas.iter().any(|m| m.xmax == mvcc::NO_XMAX))
        .map(|(r, _)| r)
        .collect())
}

fn poisoned() -> Error {
    Error::Io(std::io::Error::other(
        "nusadb-btree: engine state lock poisoned by a previous panic",
    ))
}

/// Auto-checkpoint threshold at open: a recovered log at or past this size is folded into a
/// fresh image before the engine starts serving, so the next recovery replays the (much
/// smaller) image instead of the whole history. Open-time is the one moment quiescence is free.
const AUTO_CHECKPOINT_ON_OPEN_BYTES: u64 = 8 * 1024 * 1024;

/// Checkpoint image header magic.
const CKPT_MAGIC: &[u8; 4] = b"NCKP";
/// The logical image format: replayable records only, rows included (still readable).
const CKPT_VERSION_LOGICAL: u32 = 1;
/// The single-file physical image format: header, then every page of the store, then the
/// logical records (catalog, table roots, free list, index entries, constraints, statistics,
/// sequences) that replay on top of those pages. Still readable.
const CKPT_VERSION: u32 = 2;
/// The segmented physical image format written today: header, the names of the page segments
/// it reads from, where each live page lies in them, then the same logical records. The pages
/// themselves live in immutable segment files in the pages directory beside the log.
const CKPT_VERSION_SEGMENTED: u32 = 3;
/// The sealed segmented image an encrypted database writes: a v3 header (with this version), the
/// segment names and their CRC32 in the clear, then the page directory sealed under the data key
/// with the header and names as its AAD, then the records, each sealed. The names stay readable
/// without the key so archive pruning and copies can find the segments an image needs.
const CKPT_VERSION_SEALED: u32 = 4;
/// The checksummed part of a v3 header: the v2 fields plus the number of segments it names.
const CKPT_V3_HEADER_CHECKSUMMED_LEN: usize = 40;
/// Full v3 header length.
const CKPT_V3_HEADER_LEN: usize = CKPT_V3_HEADER_CHECKSUMMED_LEN + 4;
/// Bytes of one v3 directory entry: page id (8), segment index (4), slot (4), CRC32 (4).
const CKPT_V3_ENTRY_LEN: usize = 20;
/// The checksummed part of a v1 header: magic (4) + version (4) + covered-LSN watermark (8).
const CKPT_HEADER_CHECKSUMMED_LEN: usize = 16;
/// Full v1 header length: the checksummed prefix plus its CRC32 (4).
const CKPT_HEADER_LEN: usize = CKPT_HEADER_CHECKSUMMED_LEN + 4;
/// The checksummed part of a v2 header: the v1 fields plus the page id space (8) and the
/// number of live pages the image holds (8).
const CKPT_V2_HEADER_CHECKSUMMED_LEN: usize = 32;
/// Full v2 header length.
const CKPT_V2_HEADER_LEN: usize = CKPT_V2_HEADER_CHECKSUMMED_LEN + 4;

/// Where a physical image's pages lie: the page id space, the ids it holds (ascending) with
/// their checksums, and either the offset of the first page in the image itself or the
/// segments and slots that hold them.
struct ImagePages {
    page_count: u64,
    directory: Vec<u64>,
    checksums: Vec<u32>,
    layout: PageLayout,
}

/// Page ids per `FreeAtOpen` record of an image.
const FREE_AT_OPEN_CHUNK: usize = 8192;

/// Pages [`BtreeEngine::table_page_count`] reads per hold of the reclamation gate: a few
/// milliseconds of reads from disk at most, which is what a writer may wait for.
const PAGE_COUNT_BATCH: u64 = 256;

#[cfg(test)]
thread_local! {
    /// The gate holds [`BtreeEngine::table_page_count`] took on this thread, for tests.
    static PAGE_COUNT_PIECES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The most segments one image may name. A checkpoint that would name more merges the smallest
/// ones into its new segment until the image names [`MERGED_IMAGE_SEGMENTS`].
const MAX_IMAGE_SEGMENTS: usize = 32;

/// How many segments an image names after a checkpoint merged some (see
/// [`MAX_IMAGE_SEGMENTS`]): below the limit, so the next merges come several checkpoints later.
const MERGED_IMAGE_SEGMENTS: usize = 24;

/// Merge the segments of `kept` holding the fewest live pages (the oldest first among equals)
/// into a checkpoint's new segment, until the image names [`MERGED_IMAGE_SEGMENTS`] with the new
/// one: their live pages in `carried` are written again (set to `None`), their dead ones are
/// dropped, and they leave `kept`.
fn merge_smallest_segments(carried: &mut [Option<crate::store::Carried>], kept: &mut Vec<u32>) {
    let mut live_in: HashMap<u32, u64> = HashMap::new();
    for c in carried.iter().flatten() {
        *live_in.entry(c.segment).or_default() += 1;
    }
    let mut by_size = kept.clone();
    by_size.sort_by_key(|i| (live_in.get(i).copied().unwrap_or(0), *i));
    let merge_count = (kept.len() + 1).saturating_sub(MERGED_IMAGE_SEGMENTS);
    let merged: HashSet<u32> = by_size.into_iter().take(merge_count).collect();
    for c in carried.iter_mut() {
        if c.as_ref().is_some_and(|c| merged.contains(&c.segment)) {
            *c = None;
        }
    }
    kept.retain(|i| !merged.contains(i));
}

/// What the next image reads from, as decided by `plan_segments`.
struct SegmentPlan {
    /// The segments the image lists, in index order; the new segment, if any, last.
    names: Vec<String>,
    /// Where each live page is, in directory order.
    locations: Vec<crate::store::Location>,
    /// Each live page's CRC32, in directory order.
    checksums: Vec<u32>,
    /// Directory positions of the pages the new segment holds, in slot order.
    to_write: Vec<usize>,
    /// The new segment, when any page changed.
    new_name: Option<String>,
}

impl SegmentPlan {
    /// Remove the new segment of a checkpoint that failed before any image named it.
    fn discard_new(&self, dir: &Path) {
        if let Some(name) = &self.new_name {
            let _ = std::fs::remove_file(crate::store::segment_path(dir, name));
        }
    }
}

/// Write a v3 image's header, segment table and page directory, with the CRC over both.
fn write_segment_directory(
    out: &mut impl std::io::Write,
    covered_lsn: u64,
    page_count: u64,
    live: &[u64],
    plan: &SegmentPlan,
) -> Result<()> {
    out.write_all(&ckpt_v3_header_bytes(
        CKPT_VERSION_SEGMENTED,
        covered_lsn,
        page_count,
        live.len() as u64,
        plan.names.len() as u64,
    ))?;
    let mut hasher = crc32fast::Hasher::new();
    for name in &plan.names {
        let len = u16::try_from(name.len())
            .map_err(|_| Error::Io(std::io::Error::other("nusadb-btree: segment name too long")))?;
        hasher.update(&len.to_le_bytes());
        hasher.update(name.as_bytes());
        out.write_all(&len.to_le_bytes())?;
        out.write_all(name.as_bytes())?;
    }
    for ((id, location), crc) in live.iter().zip(&plan.locations).zip(&plan.checksums) {
        let mut entry = [0u8; CKPT_V3_ENTRY_LEN];
        entry[0..8].copy_from_slice(&id.to_le_bytes());
        entry[8..12].copy_from_slice(&location.segment.to_le_bytes());
        entry[12..16].copy_from_slice(&location.slot.to_le_bytes());
        entry[16..20].copy_from_slice(&crc.to_le_bytes());
        hasher.update(&entry);
        out.write_all(&entry)?;
    }
    out.write_all(&hasher.finalize().to_le_bytes())?;
    Ok(())
}

/// Write a sealed image's header, segment names with their CRC32, and the page directory sealed
/// under `key` (see [`CKPT_VERSION_SEALED`]).
fn write_sealed_directory(
    out: &mut impl std::io::Write,
    covered_lsn: u64,
    page_count: u64,
    live: &[u64],
    plan: &SegmentPlan,
    key: &DataKey,
) -> Result<()> {
    let header = ckpt_v3_header_bytes(
        CKPT_VERSION_SEALED,
        covered_lsn,
        page_count,
        live.len() as u64,
        plan.names.len() as u64,
    );
    let mut names = Vec::new();
    for name in &plan.names {
        let len = u16::try_from(name.len())
            .map_err(|_| Error::Io(std::io::Error::other("nusadb-btree: segment name too long")))?;
        names.extend_from_slice(&len.to_le_bytes());
        names.extend_from_slice(name.as_bytes());
    }
    let mut entries = Vec::with_capacity(live.len() * CKPT_V3_ENTRY_LEN);
    for ((id, location), crc) in live.iter().zip(&plan.locations).zip(&plan.checksums) {
        entries.extend_from_slice(&id.to_le_bytes());
        entries.extend_from_slice(&location.segment.to_le_bytes());
        entries.extend_from_slice(&location.slot.to_le_bytes());
        entries.extend_from_slice(&crc.to_le_bytes());
    }
    let sealed = key
        .sealer()
        .seal(&sealed_directory_aad(&header, &names), &entries)?;
    out.write_all(&header)?;
    out.write_all(&names)?;
    out.write_all(&crc32fast::hash(&names).to_le_bytes())?;
    out.write_all(&(sealed.len() as u64).to_le_bytes())?;
    out.write_all(&sealed)?;
    Ok(())
}

/// A name no segment in `dir` or in the archive has had: the position the image covers and a
/// stamp that only grows within the process and starts from the clock, marked `-full` when the
/// segment holds every live page.
fn new_segment_name(covered_lsn: u64, full: bool, dir: &Path, archive: Option<&Path>) -> String {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    let mut stamp = LAST
        .fetch_max(now, Ordering::AcqRel)
        .max(now)
        .saturating_add(1);
    loop {
        LAST.fetch_max(stamp, Ordering::AcqRel);
        let name = format!(
            "{covered_lsn:020}-{stamp:016x}{}",
            if full { "-full" } else { "" }
        );
        let taken = crate::store::segment_path(dir, &name).exists()
            || archive.is_some_and(|a| {
                crate::store::segment_path(&a.join(ARCHIVE_PAGES), &name).exists()
            });
        if !taken {
            return name;
        }
        stamp = stamp.saturating_add(1);
    }
}

/// The subdirectory of an archive that holds the page segments its images read from.
const ARCHIVE_PAGES: &str = "pages";

/// Remove every segment file in `dir` whose name is not in `keep`. Best effort: a file that
/// cannot be removed now is removed by a later checkpoint or open.
fn remove_unreferenced_segments<'a>(dir: &Path, keep: impl Iterator<Item = &'a String>) {
    let keep: HashSet<&str> = keep.map(String::as_str).collect();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".seg"))
        else {
            continue;
        };
        if is_segment_name(name) && !keep.contains(name) {
            let _ = std::fs::remove_file(&path);
        }
    }
    // A copy into this directory that crashed leaves `<segment>.tmp` behind; no image reads it.
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".tmp"))
            .is_some_and(is_segment_name)
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Place each segment `names` lists from the pages directory `from` into `to`: a hard link
/// where the file system allows (a segment is never rewritten), otherwise a copy. A segment
/// already there is the same file (names are never reused) and stays.
fn link_segments(from: &Path, names: &[String], to: &Path) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(to).map_err(io_at("create the directory", to))?;
    for name in names {
        let target = crate::store::segment_path(to, name);
        if target.exists() {
            continue;
        }
        let source = crate::store::segment_path(from, name);
        if std::fs::hard_link(&source, &target).is_err() {
            copy_file(&source, &target)?;
        }
    }
    sync_dir(to)
}

/// Keep the segments an image reads from in the archive's pages directory, before the image
/// itself is archived as `<covered lsn>.ckpt`, so an archived image always finds them. Beside it
/// goes `<covered lsn>.segments`, the image's segment names one per line, so the archive can be
/// pruned by what its kept images name. The list is durable before any segment it names is
/// linked in, so a prune that lists the segments first and then reads the lists never removes
/// one an image is about to name. Both are written only while that image is not archived yet:
/// an image already there keeps the list that was written for it.
fn archive_segments(dir: &Path, names: &[String], archive: &Path, covered_lsn: u64) -> Result<()> {
    std::fs::create_dir_all(archive).map_err(io_at("create the directory", archive))?;
    if archive.join(format!("{covered_lsn:020}.ckpt")).exists() {
        return Ok(());
    }
    write_segment_list(archive, names, covered_lsn)?;
    link_segments(dir, names, &archive.join(ARCHIVE_PAGES))
}

/// Write `<covered lsn>.segments` in `archive`: `names`, one per line, made durable by name.
fn write_segment_list(archive: &Path, names: &[String], covered_lsn: u64) -> Result<()> {
    let list = archive.join(format!("{covered_lsn:020}.segments"));
    let scratch = list.with_extension("segments.tmp");
    let mut text = String::new();
    for name in names {
        text.push_str(name);
        text.push('\n');
    }
    crate::crypt::write_fresh(&scratch, text.as_bytes())?;
    std::fs::rename(&scratch, &list).map_err(io_from_to("rename", &scratch, &list))?;
    sync_dir(archive)
}

/// The segments the image at `image` reads from; empty for an image that holds its own pages
/// or none.
fn image_segment_names(image: &Path) -> Result<Vec<String>> {
    use std::io::Read;
    // A sealed image names its segments in the clear, so no key is needed.
    let mut file = File::open(image).map_err(io_at("open", image))?;
    let mut header = [0u8; CKPT_V3_HEADER_LEN];
    if file.read_exact(&mut header).is_ok()
        && header.get(0..4) == Some(CKPT_MAGIC.as_slice())
        && header.get(4..8) == Some(CKPT_VERSION_SEALED.to_le_bytes().as_slice())
    {
        let corrupt = |what: &str| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "nusadb-btree: checkpoint image {} is invalid ({what})",
                    image.display()
                ),
            ))
        };
        let (checksummed, crc) = header.split_at(CKPT_V3_HEADER_CHECKSUMMED_LEN);
        if crc32fast::hash(checksummed).to_le_bytes().as_slice() != crc {
            return Err(corrupt("header checksum mismatch"));
        }
        let len = file.metadata()?.len();
        return Ok(read_sealed_names(&mut file, &header, len, &corrupt)?.0);
    }
    drop(file);
    Ok(match read_checkpoint_image(image, None)?.pages {
        Some(ImagePages {
            layout: PageLayout::Segments { names, .. },
            ..
        }) => names,
        _ => Vec::new(),
    })
}

/// Where the pages of an image are stored.
enum PageLayout {
    /// In the image file, from this offset, in directory order.
    Inline { offset: u64 },
    /// In the named segment files, page `n` of the directory at `locations[n]`.
    Segments {
        names: Vec<String>,
        locations: Vec<crate::store::Location>,
    },
}

/// The v3 header: `NCKP` + version + covered LSN + page id space + live pages + segment count +
/// CRC32 of the fields before it.
fn ckpt_v3_header_bytes(
    version: u32,
    covered_lsn: u64,
    page_count: u64,
    live: u64,
    segments: u64,
) -> [u8; CKPT_V3_HEADER_LEN] {
    let mut header = [0u8; CKPT_V3_HEADER_LEN];
    header[0..4].copy_from_slice(CKPT_MAGIC);
    header[4..8].copy_from_slice(&version.to_le_bytes());
    header[8..16].copy_from_slice(&covered_lsn.to_le_bytes());
    header[16..24].copy_from_slice(&page_count.to_le_bytes());
    header[24..32].copy_from_slice(&live.to_le_bytes());
    header[32..40].copy_from_slice(&segments.to_le_bytes());
    let crc = crc32fast::hash(&header[0..CKPT_V3_HEADER_CHECKSUMMED_LEN]);
    header[40..44].copy_from_slice(&crc.to_le_bytes());
    header
}

/// What a checkpoint image holds: its logical records, the log position it covers, and for a
/// physical image where its page section lies.
struct ImageContents {
    records: Vec<WalRecord>,
    covered_lsn: u64,
    /// The page section; `None` for a logical image.
    pages: Option<ImagePages>,
}

/// The error every operation gets once the engine stopped after a storage error.
fn stopped_error(reason: &str) -> Error {
    Error::Io(std::io::Error::other(format!(
        "nusadb-btree: the database stopped after a storage error interrupted a change ({reason}); \
         restart it to recover from its log"
    )))
}

/// Refuse `path` when it is a link: a lock file is never followed, so taking a lock cannot create
/// or touch a file outside the database's directory.
fn refuse_link(path: &Path) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "nusadb-btree: {} is a link; a lock file is never followed. Remove it",
                path.display()
            ),
        )));
    }
    Ok(())
}

/// How long [`lock_database`] keeps trying a lock it found held before refusing.
const LOCK_RETRY: Duration = Duration::from_millis(250);

/// Take the exclusive lock on the database whose log is `wal`.
///
/// The lock is the file `<wal>.lock`, created if needed (its directory must exist). It is refused
/// while another holder has it, in another process or in this one: two writers on one database
/// would interleave its log and remove each other's page segments. The lock is released when the
/// returned file is dropped, and by the operating system when the process ends, however it ends.
/// An engine takes it when it opens; anything else that changes or removes a database's files (a
/// restore, a seed, removing a dropped database's directory) takes it first.
///
/// A lock found held is tried again for up to a quarter of a second before it is refused. Starting a
/// child process copies every open file of the parent into the child until the child's program
/// replaces it, so a lock its holder has just released can stay held for that moment by a
/// process that never meant to hold it (measured on macOS: 60 of 20,000 releases made during
/// another thread's process starts). A holder that really has the database open still holds it
/// after the wait.
///
/// A lock file that is a link is refused, never followed.
///
/// # Errors
/// Refused as above; propagates I/O errors.
pub fn lock_database(wal: &Path) -> Result<File> {
    let path = lock_path(wal);
    refuse_link(&path)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(io_at("open", &path))?;
    let started = Instant::now();
    let mut outcome = file.try_lock();
    while matches!(outcome, Err(std::fs::TryLockError::WouldBlock))
        && started.elapsed() < LOCK_RETRY
    {
        std::thread::sleep(Duration::from_millis(5));
        outcome = file.try_lock();
    }
    match outcome {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!(
                "nusadb-btree: the database at {} is already open in another process (it holds \
                 {}); stop that process before opening it here",
                wal.display(),
                path.display()
            ),
        ))),
        Err(std::fs::TryLockError::Error(e)) => Err(io_at("lock", &path)(e)),
    }
}

/// Remove what a crashed checkpoint or restore left beside the log: a `.ckpt.tmp` is a checkpoint
/// that crashed before its atomic rename (never named, never authoritative), and a restore that
/// crashed before or during its publish leaves its scratch files behind. Nothing reads them.
fn remove_leftover_scratch(path: &Path) {
    let _ = std::fs::remove_file(ckpt_tmp_path(path));
    let scratch = restore_scratch_path(path);
    let _ = std::fs::remove_file(ckpt_tmp_path(&scratch));
    let _ = std::fs::remove_file(ckpt_path(&scratch));
    let _ = std::fs::remove_dir_all(pages_dir(&scratch));
    let _ = std::fs::remove_file(spill_path(&scratch));
    let _ = std::fs::remove_file(lock_path(&scratch));
    let _ = std::fs::remove_file(crate::crypt::envelope_path(&scratch));
    remove_format_files(&scratch);
    let _ = std::fs::remove_file(scratch);
}

/// Remove the format file of a restore's scratch database and its scratch copy.
fn remove_format_files(scratch: &Path) {
    let format = crate::format::format_path(scratch);
    let mut tmp = format.clone().into_os_string();
    tmp.push(".tmp");
    let _ = std::fs::remove_file(tmp);
    let _ = std::fs::remove_file(format);
}

/// What [`prune_archive`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneStats {
    /// Archived images removed.
    pub images: usize,
    /// Archived log segments removed.
    pub logs: usize,
    /// Page segments no remaining image reads from, removed.
    pub page_segments: usize,
    /// Superseded histories (left by restores) removed.
    pub superseded: usize,
}

/// Prune a database's checkpoint archive to what a restore to any moment from `keep_from` needs.
///
/// `keep_from` is in milliseconds since the Unix epoch. Removed are the images before the newest
/// image archived at or before that moment, the log segments that image already covers, the page
/// segments no remaining image reads from, and superseded histories set aside before it. The
/// image chosen as the base is never removed, so the archive always holds one to restore from. An image's
/// moment is when it was archived (its file's modification time).
///
/// Run it while no restore uses the archive. Checkpoints may keep archiving meanwhile: the page
/// segments are listed before the segment lists are read, every list present keeps what it names
/// (the list of an image being archived included), and a list is durable before any segment it
/// names is linked in, so a segment an image is about to name is never removed. A
/// standby following the archive must have applied the removed log segments, or it stops and has
/// to be seeded again.
///
/// # Errors
/// Refused while a restore's fork of the archive is unfinished, or for an archive in a newer
/// data format; propagates I/O errors.
pub fn prune_archive(archive: &Path, keep_from: u64) -> Result<PruneStats> {
    crate::format::check_archive(archive)?;
    if PendingFork::read(archive)?.is_some() {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!(
                "nusadb-btree: a restore's fork of {} is unfinished; it is settled when a \
                 database opens with the archive, and the archive can be pruned after that",
                archive.display()
            ),
        )));
    }
    let mut stats = PruneStats::default();
    let (images, segments) = list_archive_readonly(archive)?;
    let mut base = None;
    for &lsn in &images {
        if archived_at(&archive.join(format!("{lsn:020}.ckpt")))? <= keep_from {
            base = Some(lsn);
        }
    }
    if let Some(base) = base {
        for &lsn in images.iter().filter(|&&lsn| lsn < base) {
            let image = archive.join(format!("{lsn:020}.ckpt"));
            std::fs::remove_file(&image).map_err(io_at("remove", &image))?;
            let _ = std::fs::remove_file(archive.join(format!("{lsn:020}.segments")));
            stats.images += 1;
        }
        // A log segment `<lsn>.log` holds the records up to `lsn`; the base image holds them all.
        for &lsn in segments.iter().filter(|&&lsn| lsn <= base) {
            let segment = archive.join(format!("{lsn:020}.log"));
            std::fs::remove_file(&segment).map_err(io_at("remove", &segment))?;
            stats.logs += 1;
        }
        sync_dir(archive)?;
    }
    // Page segments: list the files first, then what the remaining images read from.
    let pages = archive.join(ARCHIVE_PAGES);
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&pages) {
        for entry in entries {
            let path = entry.map_err(io_at("read the directory", &pages))?.path();
            if let Some(name) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".seg"))
                .filter(|n| is_segment_name(n))
            {
                files.push((name.to_owned(), path));
            }
        }
    }
    // Every segment list in the archive keeps what it names, including the list of an image a
    // checkpoint is archiving right now: its list and segments are in place before its image.
    // A list below the base with no image of its own is what a checkpoint that stopped before
    // archiving its image left; it names nothing a restore can reach.
    let mut keep: HashSet<String> = HashSet::new();
    let (remaining, _) = list_archive_readonly(archive)?;
    for entry in std::fs::read_dir(archive).map_err(io_at("read the directory", archive))? {
        let path = entry.map_err(io_at("read the directory", archive))?.path();
        let Some(lsn) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".segments"))
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        if base.is_some_and(|base| lsn < base) && !remaining.contains(&lsn) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let list = std::fs::read_to_string(&path).map_err(io_at("read", &path))?;
        keep.extend(list.lines().map(str::to_owned));
    }
    for lsn in remaining {
        // An image archived before segment lists were kept: read its names from the image.
        if !archive.join(format!("{lsn:020}.segments")).exists() {
            keep.extend(image_segment_names(
                &archive.join(format!("{lsn:020}.ckpt")),
            )?);
        }
    }
    for (name, path) in files {
        if !keep.contains(&name) {
            std::fs::remove_file(&path).map_err(io_at("remove", &path))?;
            stats.page_segments += 1;
        }
    }
    if stats.page_segments > 0 {
        sync_dir(&pages)?;
    }
    // Histories a restore set aside, once older than the window.
    for entry in std::fs::read_dir(archive).map_err(io_at("read the directory", archive))? {
        let path = entry.map_err(io_at("read the directory", archive))?.path();
        let superseded = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("superseded-"));
        if superseded && path.is_dir() && archived_at(&path)? <= keep_from {
            std::fs::remove_dir_all(&path).map_err(io_at("remove the directory", &path))?;
            stats.superseded += 1;
        }
    }
    Ok(stats)
}

/// When the file or directory at `path` was archived, in milliseconds since the Unix epoch: the
/// time it was last modified.
fn archived_at(path: &Path) -> Result<u64> {
    let metadata = std::fs::metadata(path).map_err(io_at("read the metadata of", path))?;
    let modified = metadata
        .modified()
        .map_err(io_at("read the modification time of", path))?;
    Ok(modified
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)))
}

/// What [`BtreeEngine::backup_into`] copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupInfo {
    /// The log position the copied image covers.
    pub covered_lsn: u64,
    /// When the last transaction the image holds committed, if it holds one.
    pub image_unix_ms: Option<u64>,
    /// How many page segments the copy reads from.
    pub segments: usize,
}

/// Releases a backup's pin on the page segments when dropped.
struct BackupPin<'a>(&'a Mutex<usize>);

impl Drop for BackupPin<'_> {
    fn drop(&mut self) {
        if let Ok(mut backups) = self.0.lock() {
            *backups = backups.saturating_sub(1);
        }
    }
}

/// The database lock file beside the log: `<wal>.lock`.
fn lock_path(wal: &Path) -> std::path::PathBuf {
    let mut path = wal.as_os_str().to_owned();
    path.push(".lock");
    std::path::PathBuf::from(path)
}

/// The spill file beside the log: `<wal>.spill`.
fn spill_path(wal: &Path) -> std::path::PathBuf {
    let mut path = wal.as_os_str().to_owned();
    path.push(".spill");
    std::path::PathBuf::from(path)
}

/// The scratch file changed pages may leave memory for, beside the log (`<wal>.spill`). It is
/// never read by recovery; where the platform allows, it is unlinked at once and vanishes with
/// the process. Elsewhere it stays when the engine closes, and the next open empties it; a
/// restore removes the one of its scratch database, which nothing opens again.
fn open_spill_file(wal: &Path) -> Result<File> {
    let path = spill_path(wal);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(io_at("create", &path))?;
    #[cfg(unix)]
    let _ = std::fs::remove_file(&path);
    Ok(file)
}

/// The image path beside the log: `<wal>.ckpt`.
fn ckpt_path(wal: &Path) -> std::path::PathBuf {
    let mut p = wal.as_os_str().to_owned();
    p.push(".ckpt");
    p.into()
}

/// The image's scratch path: `<wal>.ckpt.tmp` — written and fsynced first, renamed into place
/// only when complete, so a named image is complete by construction.
fn ckpt_tmp_path(wal: &Path) -> std::path::PathBuf {
    let mut p = wal.as_os_str().to_owned();
    p.push(".ckpt.tmp");
    p.into()
}

/// Load the checkpoint image, if one exists: its records (replayed before the log suffix) and
/// the LSN watermark it covers. No image means "replay the whole log" — `(empty, 0)`.
///
/// A *named* image is complete by construction (fsynced before its atomic rename), so any
/// validation failure here is bit-rot or tampering — and by the time an image exists the log
/// prefix it covers is gone, so falling back to the log would silently lose everything the
/// image holds. Refuse loudly instead, the same stance recovery takes on a mid-log hole.
#[allow(
    clippy::too_many_lines,
    reason = "one validation sequence over the header, the page section and the records"
)]
fn read_checkpoint_image(path: &Path, key: Option<&DataKey>) -> Result<ImageContents> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ImageContents {
                records: Vec::new(),
                covered_lsn: 0,
                pages: None,
            });
        },
        Err(e) => return Err(io_at("open", path)(e)),
    };
    let corrupt = |what: &str| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "nusadb-btree: checkpoint image {} is invalid ({what}); refusing to open (the \
                 log prefix it covers was truncated, so ignoring the image would silently lose \
                 the data it holds). Restore the image from a backup or repair it before \
                 reopening.",
                path.display()
            ),
        ))
    };
    let len = file
        .metadata()
        .map_err(io_at("read the metadata of", path))?
        .len();
    let mut prefix = [0u8; 8];
    if file.read_exact(&mut prefix).is_err() || prefix[0..4] != *CKPT_MAGIC {
        return Err(corrupt("bad magic"));
    }
    let version = u32::from_le_bytes([prefix[4], prefix[5], prefix[6], prefix[7]]);
    let (checksummed_len, header_len) = match version {
        CKPT_VERSION_LOGICAL => (CKPT_HEADER_CHECKSUMMED_LEN, CKPT_HEADER_LEN),
        CKPT_VERSION => (CKPT_V2_HEADER_CHECKSUMMED_LEN, CKPT_V2_HEADER_LEN),
        CKPT_VERSION_SEGMENTED | CKPT_VERSION_SEALED => {
            (CKPT_V3_HEADER_CHECKSUMMED_LEN, CKPT_V3_HEADER_LEN)
        },
        newer if newer > CKPT_VERSION_SEALED => {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "nusadb-btree: checkpoint image {} is in image version {newer}, written by a \
                     newer release; this release reads image versions {CKPT_VERSION_SEALED} \
                     and older. Open the database with the release that wrote it or a newer one",
                    path.display()
                ),
            )));
        },
        _ => return Err(corrupt("unsupported format version")),
    };
    // An encrypted database reads sealed images only, and a sealed image needs the key: a
    // plain image put in place of a sealed one would otherwise be read as the database.
    match (version == CKPT_VERSION_SEALED, key.is_some()) {
        (true, false) => {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "nusadb-btree: checkpoint image {} is encrypted; open it with its key",
                    path.display()
                ),
            )));
        },
        (false, true) => return Err(corrupt("an encrypted database's image is not sealed")),
        _ => {},
    }
    let mut header = vec![0u8; header_len];
    file.seek(SeekFrom::Start(0))
        .map_err(io_at("seek in", path))?;
    file.read_exact(&mut header)
        .map_err(|_| corrupt("truncated header"))?;
    let (checksummed, crc_bytes) = header.split_at(checksummed_len);
    // Validate the header CRC before trusting any field it protects — above all `covered_lsn`,
    // which decides which committed log records recovery skips.
    let stored = u32::from_le_bytes(crc_bytes.try_into().map_err(|_| corrupt("short header"))?);
    if crc32fast::hash(checksummed) != stored {
        return Err(corrupt("header checksum mismatch"));
    }
    let field = |at: usize| {
        checksummed
            .get(at..at + 8)
            .and_then(|b| b.try_into().ok())
            .map(u64::from_le_bytes)
    };
    let covered_lsn = field(8).ok_or_else(|| corrupt("short header"))?;
    let pages = if version == CKPT_VERSION {
        let page_count = field(16).ok_or_else(|| corrupt("short header"))?;
        let live = field(24).ok_or_else(|| corrupt("short header"))?;
        Some(read_page_section(
            &mut file,
            len,
            header_len as u64,
            page_count,
            live,
            &corrupt,
        )?)
    } else if version == CKPT_VERSION_SEGMENTED {
        let page_count = field(16).ok_or_else(|| corrupt("short header"))?;
        let live = field(24).ok_or_else(|| corrupt("short header"))?;
        let segments = field(32).ok_or_else(|| corrupt("short header"))?;
        Some(read_segment_directory(
            &mut file, len, page_count, live, segments, &corrupt,
        )?)
    } else if version == CKPT_VERSION_SEALED {
        let page_count = field(16).ok_or_else(|| corrupt("short header"))?;
        let live = field(24).ok_or_else(|| corrupt("short header"))?;
        let segments = field(32).ok_or_else(|| corrupt("short header"))?;
        let key = key.ok_or_else(|| corrupt("no key"))?;
        Some(read_sealed_directory(
            &mut file, &header, len, page_count, live, segments, key, &corrupt,
        )?)
    } else {
        None
    };
    let mut body = Vec::new();
    file.read_to_end(&mut body).map_err(io_at("read", path))?;
    let seal = key.map(|key| key.image_seal(covered_lsn));
    let prefix = nusadb_wal::recover_sealed_prefix(&body, seal.as_ref()).map_err(|hole| {
        if hole.forged {
            corrupt("a record fails authentication: altered, or sealed under another key")
        } else {
            corrupt("corrupt record body")
        }
    })?;
    // A torn tail is a valid state for a crash-interrupted LOG; an image was fsynced complete
    // before it got its name, so trailing garbage is corruption, not a crash artifact.
    if prefix.good_bytes != body.len() as u64 {
        return Err(corrupt("trailing bytes after the last valid record"));
    }
    Ok(ImageContents {
        records: prefix.records.into_iter().map(|(_, r)| r).collect(),
        covered_lsn,
        pages,
    })
}

/// Read a physical image's directory and page checksum table, checking both, and leave `file`
/// positioned at the logical records that follow. The pages themselves are not read.
fn read_page_section(
    file: &mut File,
    len: u64,
    header_len: u64,
    page_count: u64,
    live: u64,
    corrupt: &dyn Fn(&str) -> Error,
) -> Result<ImagePages> {
    use std::io::{Read, Seek, SeekFrom};
    let dir_bytes = live
        .checked_mul(8)
        .filter(|&b| b <= len)
        .ok_or_else(|| corrupt("page directory larger than the image"))?;
    let mut raw = vec![0u8; usize::try_from(dir_bytes).map_err(|_| corrupt("page directory"))?];
    file.read_exact(&mut raw)
        .map_err(|_| corrupt("truncated page directory"))?;
    let directory: Vec<u64> = raw
        .chunks_exact(8)
        .filter_map(|c| c.try_into().ok().map(u64::from_le_bytes))
        .collect();
    if !directory.is_sorted_by(|a, b| a < b) || directory.last().is_some_and(|&id| id >= page_count)
    {
        return Err(corrupt("page directory out of order or out of range"));
    }
    let offset = header_len + dir_bytes;
    let page_bytes = live
        .checked_mul(nusadb_core::PAGE_SIZE as u64)
        .and_then(|b| b.checked_add(offset))
        .filter(|&end| end <= len)
        .ok_or_else(|| corrupt("truncated page section"))?;
    file.seek(SeekFrom::Start(page_bytes))?;
    // After the pages: a CRC32 per page, then one CRC32 over the directory and that table.
    let table_bytes =
        usize::try_from(live.saturating_mul(4)).map_err(|_| corrupt("page checksum table"))?;
    let mut table = vec![0u8; table_bytes + 4];
    file.read_exact(&mut table)
        .map_err(|_| corrupt("truncated page checksum table"))?;
    let (table, stored) = table.split_at(table_bytes);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&raw);
    hasher.update(table);
    let stored = u32::from_le_bytes(stored.try_into().map_err(|_| corrupt("page checksum"))?);
    if hasher.finalize() != stored {
        return Err(corrupt("page directory checksum mismatch"));
    }
    let checksums: Vec<u32> = table
        .chunks_exact(4)
        .filter_map(|c| c.try_into().ok().map(u32::from_le_bytes))
        .collect();
    Ok(ImagePages {
        page_count,
        directory,
        checksums,
        layout: PageLayout::Inline { offset },
    })
}

/// Read a segmented image's segment names and page directory, checking the CRC over both, and
/// leave `file` positioned at the logical records that follow.
fn read_segment_directory(
    file: &mut File,
    len: u64,
    page_count: u64,
    live: u64,
    segments: u64,
    corrupt: &dyn Fn(&str) -> Error,
) -> Result<ImagePages> {
    use std::io::Read;
    let mut hasher = crc32fast::Hasher::new();
    // Each name costs at least its two length bytes, so the count is bounded by the file.
    if segments.saturating_mul(2) > len {
        return Err(corrupt("segment table larger than the image"));
    }
    let mut names = Vec::with_capacity(usize::try_from(segments).unwrap_or(0));
    for _ in 0..segments {
        let mut len_bytes = [0u8; 2];
        file.read_exact(&mut len_bytes)
            .map_err(|_| corrupt("truncated segment table"))?;
        hasher.update(&len_bytes);
        let mut name = vec![0u8; usize::from(u16::from_le_bytes(len_bytes))];
        file.read_exact(&mut name)
            .map_err(|_| corrupt("truncated segment table"))?;
        hasher.update(&name);
        let name = String::from_utf8(name).map_err(|_| corrupt("segment name"))?;
        if !is_segment_name(&name) {
            return Err(corrupt("segment name"));
        }
        names.push(name);
    }
    let dir_bytes = live
        .checked_mul(CKPT_V3_ENTRY_LEN as u64)
        .filter(|&b| b <= len)
        .ok_or_else(|| corrupt("page directory larger than the image"))?;
    let mut raw = vec![0u8; usize::try_from(dir_bytes).map_err(|_| corrupt("page directory"))?];
    file.read_exact(&mut raw)
        .map_err(|_| corrupt("truncated page directory"))?;
    hasher.update(&raw);
    let mut stored = [0u8; 4];
    file.read_exact(&mut stored)
        .map_err(|_| corrupt("truncated page directory"))?;
    if hasher.finalize() != u32::from_le_bytes(stored) {
        return Err(corrupt("page directory checksum mismatch"));
    }
    let mut directory = Vec::with_capacity(raw.len() / CKPT_V3_ENTRY_LEN);
    let mut locations = Vec::with_capacity(raw.len() / CKPT_V3_ENTRY_LEN);
    let mut checksums = Vec::with_capacity(raw.len() / CKPT_V3_ENTRY_LEN);
    for entry in raw.chunks_exact(CKPT_V3_ENTRY_LEN) {
        let word = |at: usize, n: usize| entry.get(at..at + n);
        let id = word(0, 8)
            .and_then(|b| b.try_into().ok())
            .map(u64::from_le_bytes);
        let segment = word(8, 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes);
        let slot = word(12, 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes);
        let crc = word(16, 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes);
        let (Some(id), Some(segment), Some(slot), Some(crc)) = (id, segment, slot, crc) else {
            return Err(corrupt("page directory entry"));
        };
        if segment as usize >= names.len() {
            return Err(corrupt(
                "page directory names a segment the image does not list",
            ));
        }
        directory.push(id);
        locations.push(crate::store::Location { segment, slot });
        checksums.push(crc);
    }
    if !directory.is_sorted_by(|a, b| a < b) || directory.last().is_some_and(|&id| id >= page_count)
    {
        return Err(corrupt("page directory out of order or out of range"));
    }
    Ok(ImagePages {
        page_count,
        directory,
        checksums,
        layout: PageLayout::Segments { names, locations },
    })
}

/// Read a segment name table of `segments` names, returning the names and the raw bytes read.
fn read_segment_names(
    file: &mut File,
    len: u64,
    segments: u64,
    corrupt: &dyn Fn(&str) -> Error,
) -> Result<(Vec<String>, Vec<u8>)> {
    use std::io::Read;
    if segments.saturating_mul(2) > len {
        return Err(corrupt("segment table larger than the image"));
    }
    let mut raw = Vec::new();
    let mut names = Vec::with_capacity(usize::try_from(segments).unwrap_or(0));
    for _ in 0..segments {
        let mut len_bytes = [0u8; 2];
        file.read_exact(&mut len_bytes)
            .map_err(|_| corrupt("truncated segment table"))?;
        raw.extend_from_slice(&len_bytes);
        let mut name = vec![0u8; usize::from(u16::from_le_bytes(len_bytes))];
        file.read_exact(&mut name)
            .map_err(|_| corrupt("truncated segment table"))?;
        raw.extend_from_slice(&name);
        let name = String::from_utf8(name).map_err(|_| corrupt("segment name"))?;
        if !is_segment_name(&name) {
            return Err(corrupt("segment name"));
        }
        names.push(name);
    }
    Ok((names, raw))
}

/// The segment names of a sealed image, read without its key: the header, then the names and
/// their CRC32, all in the clear.
fn read_sealed_names(
    file: &mut File,
    header: &[u8],
    len: u64,
    corrupt: &dyn Fn(&str) -> Error,
) -> Result<(Vec<String>, Vec<u8>)> {
    use std::io::Read;
    let segments = header
        .get(32..40)
        .and_then(|b| b.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or_else(|| corrupt("short header"))?;
    let (names, raw) = read_segment_names(file, len, segments, corrupt)?;
    let mut stored = [0u8; 4];
    file.read_exact(&mut stored)
        .map_err(|_| corrupt("truncated segment table"))?;
    if crc32fast::hash(&raw) != u32::from_le_bytes(stored) {
        return Err(corrupt("segment table checksum mismatch"));
    }
    Ok((names, raw))
}

/// The AAD of a sealed image's page directory: its domain, the image header and the raw segment
/// name table, so the directory cannot be paired with another image's header or names.
fn sealed_directory_aad(header: &[u8], names: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(1 + header.len() + names.len());
    aad.push(crate::crypt::DOMAIN_DIRECTORY);
    aad.extend_from_slice(header);
    aad.extend_from_slice(names);
    aad
}

/// Read a sealed image's segment names and page directory, opening the directory with `key`,
/// and leave `file` positioned at the sealed records that follow.
#[allow(
    clippy::too_many_arguments,
    reason = "the header fields are passed as read, beside the file and the key"
)]
fn read_sealed_directory(
    file: &mut File,
    header: &[u8],
    len: u64,
    page_count: u64,
    live: u64,
    segments: u64,
    key: &DataKey,
    corrupt: &dyn Fn(&str) -> Error,
) -> Result<ImagePages> {
    use std::io::Read;
    let (names, raw_names) = read_sealed_names(file, header, len, corrupt)?;
    if names.len() as u64 != segments {
        return Err(corrupt("segment table"));
    }
    let mut sealed_len = [0u8; 8];
    file.read_exact(&mut sealed_len)
        .map_err(|_| corrupt("truncated page directory"))?;
    let sealed_len = u64::from_le_bytes(sealed_len);
    let expected = live
        .checked_mul(CKPT_V3_ENTRY_LEN as u64)
        .and_then(|b| b.checked_add(nusadb_wal::crypto::SEAL_OVERHEAD as u64))
        .filter(|&b| b == sealed_len && b <= len)
        .ok_or_else(|| corrupt("page directory size"))?;
    let mut sealed = vec![0u8; usize::try_from(expected).map_err(|_| corrupt("page directory"))?];
    file.read_exact(&mut sealed)
        .map_err(|_| corrupt("truncated page directory"))?;
    let raw = key
        .sealer()
        .open(&sealed_directory_aad(header, &raw_names), &sealed)
        .ok_or_else(|| {
            corrupt("the page directory fails authentication: altered, or sealed under another key")
        })?;
    let (directory, locations, checksums) = parse_directory_entries(&raw, names.len(), corrupt)?;
    if !directory.is_sorted_by(|a, b| a < b) || directory.last().is_some_and(|&id| id >= page_count)
    {
        return Err(corrupt("page directory out of order or out of range"));
    }
    Ok(ImagePages {
        page_count,
        directory,
        checksums,
        layout: PageLayout::Segments { names, locations },
    })
}

/// The entries of a v3 or sealed page directory: page ids, locations and CRC32s.
type DirectoryEntries = (Vec<u64>, Vec<crate::store::Location>, Vec<u32>);

/// Parse page directory entries, each naming one of `segments` segments.
fn parse_directory_entries(
    raw: &[u8],
    segments: usize,
    corrupt: &dyn Fn(&str) -> Error,
) -> Result<DirectoryEntries> {
    let mut directory = Vec::with_capacity(raw.len() / CKPT_V3_ENTRY_LEN);
    let mut locations = Vec::with_capacity(raw.len() / CKPT_V3_ENTRY_LEN);
    let mut checksums = Vec::with_capacity(raw.len() / CKPT_V3_ENTRY_LEN);
    for entry in raw.chunks_exact(CKPT_V3_ENTRY_LEN) {
        let word = |at: usize, n: usize| entry.get(at..at + n);
        let id = word(0, 8)
            .and_then(|b| b.try_into().ok())
            .map(u64::from_le_bytes);
        let segment = word(8, 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes);
        let slot = word(12, 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes);
        let crc = word(16, 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes);
        let (Some(id), Some(segment), Some(slot), Some(crc)) = (id, segment, slot, crc) else {
            return Err(corrupt("page directory entry"));
        };
        if segment as usize >= segments {
            return Err(corrupt(
                "page directory names a segment the image does not list",
            ));
        }
        directory.push(id);
        locations.push(crate::store::Location { segment, slot });
        checksums.push(crc);
    }
    Ok((directory, locations, checksums))
}

/// Whether `name` is one this engine gives a segment: a log position, a dash, a hex stamp, and
/// an optional `-full` mark. Nothing else is ever read or removed as a segment.
fn is_segment_name(name: &str) -> bool {
    let base = name.strip_suffix("-full").unwrap_or(name);
    let Some((position, stamp)) = base.split_once('-') else {
        return false;
    };
    position.len() == 20
        && position.bytes().all(|b| b.is_ascii_digit())
        && !stamp.is_empty()
        && stamp.len() <= 16
        && stamp.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Open the pages of an image whose single-file pages lie in `image`, or whose segments lie in
/// `dir`.
fn open_page_file(
    image: &Path,
    dir: &Path,
    pages: ImagePages,
    key: Option<Arc<DataKey>>,
) -> Result<PageFile> {
    match pages.layout {
        PageLayout::Inline { offset } => PageFile::open(
            image,
            offset,
            pages.page_count,
            pages.directory,
            pages.checksums,
        ),
        PageLayout::Segments { names, locations } => PageFile::open_segments(
            dir,
            &names,
            pages.page_count,
            pages.directory,
            locations,
            pages.checksums,
            key,
        ),
    }
}

/// The pages directory beside the log: `<wal>.pages`, where segment files live.
fn pages_dir(wal: &Path) -> std::path::PathBuf {
    let mut p = wal.as_os_str().to_owned();
    p.push(".pages");
    p.into()
}

impl BtreeEngine {
    /// Serialize the whole committed state as replayable log records, in dependency order.
    /// Runs under the checkpoint's quiesce (every domain locked, no active transactions), so
    /// every version stamp in the trees and indexes belongs to a settled transaction: a row or
    /// entry with a live range (`xmax == NO_XMAX`) is committed-alive, anything else is
    /// committed-dead and stays out of the image.
    ///
    /// One behavior it deliberately does not preserve: the `next_row_id` / `next_table_id` /
    /// `next_index_id` high-water marks. Replay re-derives them as `max(live id) + 1`, so an id
    /// belonging to an object dropped before the checkpoint may be reused after a restart. Safe
    /// because everything that could collide with it — the dropped object, its rows, its index
    /// entries — is gone from the image, so no live reference points at the reused id; but it is a
    /// relaxation of the pre-checkpoint "ids never repeat across a restart" invariant. An index id
    /// a constraint or foreign key still names counts as live: a database written by an earlier
    /// release may hold a constraint whose index is gone, and its id is never reused.
    ///
    /// Reads `IndexState::data` (rank 4) while holding `txns`/`seqs`/`wal` (ranks 6/7/9), which
    /// inverts the rank order — safe *only* because the caller holds the rank-2 catalog **write**
    /// guard, which drains every operation at ranks 3-5, so no one else can be holding an index
    /// latch to deadlock against.
    #[allow(
        clippy::too_many_lines,
        reason = "a flat one-family-per-block emitter mirroring replay_op; splitting it would \
                  scatter the image's dependency order"
    )]
    fn emit_image(
        cat: &Catalog,
        seqs: &SeqDomain,
        synthetic_txn: u64,
        stamp: u64,
        free_at_open: &[u64],
        sink: &mut dyn FnMut(&WalRecord) -> Result<()>,
    ) -> Result<()> {
        let mut emit = |op: LoggedOp| sink(&op.to_record());
        // Pages of temporary objects the image carries all the same: freed at open. In chunks,
        // so no one record grows with a large temporary table.
        for chunk in free_at_open.chunks(FREE_AT_OPEN_CHUNK) {
            emit(LoggedOp::FreeAtOpen {
                pages: chunk.to_vec(),
            })?;
        }
        // The pages themselves precede these records in the image; the records say which page
        // roots each table, so nothing is re-inserted at open.
        let mut sorted_ns: Vec<_> = cat.namespaces.iter().collect();
        sorted_ns.sort_by_key(|(id, _)| **id);
        for (id, name) in sorted_ns {
            // A non-durable temp schema is excluded from the image (with its tables, above/below).
            if !cat.ns_is_durable(*id) {
                continue;
            }
            emit(LoggedOp::SchemaCreate {
                txn: synthetic_txn,
                id: *id,
                name: name.clone(),
            })?;
        }
        // Non-durable (temp) tables are excluded from the checkpoint image entirely — this single
        // filter keeps both the schema-declaration loop and the rows loop below from emitting them,
        // so a temp table never persists across a restart.
        let mut sorted_tables: Vec<_> = cat
            .tables
            .iter()
            .filter(|(id, _)| cat.table_is_durable(**id))
            .collect();
        sorted_tables.sort_by_key(|(id, _)| **id);
        for (id, t) in &sorted_tables {
            // The full version history is re-declared: the lowest version as the CREATE, each
            // later one as the ALTER that advanced to it — so `schema_for_version` answers
            // after recovery exactly as before.
            let mut versions: Vec<_> = t.schema_history.iter().collect();
            versions.sort_by_key(|(v, _)| **v);
            let mut versions = versions.into_iter();
            let Some((_, first)) = versions.next() else {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("nusadb-btree: table {id} has an empty schema history"),
                )));
            };
            let def_of = |schema: &TableSchema| TableDef {
                schema: schema.schema.clone(),
                name: schema.name.clone(),
                columns: schema.columns.clone(),
            };
            emit(LoggedOp::TableRoot {
                table: **id,
                root: t.root_id().0,
                next_row_id: t.write.lock().map_err(|_| poisoned())?.next_row_id,
            })?;
            emit(LoggedOp::CreateTable {
                txn: synthetic_txn,
                table: **id,
                def: def_of(first),
            })?;
            for (version, schema) in versions {
                emit(LoggedOp::AlterSchema {
                    txn: synthetic_txn,
                    table: **id,
                    version: *version,
                    def: def_of(schema),
                })?;
            }
        }
        let mut sorted_indexes: Vec<_> = cat.indexes.iter().collect();
        sorted_indexes.sort_by_key(|(id, _)| **id);
        for (id, idx) in sorted_indexes {
            // Skip indexes on non-durable temp tables.
            if !cat.index_is_durable(*id) {
                continue;
            }
            // The entries live in the image's pages; the index opens its trees at these roots.
            // Only entries too large for an index page ride as records.
            let data = idx.data.read().map_err(|_| poisoned())?;
            emit(LoggedOp::IndexRoot {
                index: *id,
                root: data.root.0,
                alive_root: data.alive_root.0,
            })?;
            emit(LoggedOp::CreateIndex {
                txn: synthetic_txn,
                index: *id,
                def: idx.def.clone(),
            })?;
            for (key, rows) in &data.big {
                for (row_id, metas) in rows {
                    if metas.iter().any(|m| m.xmax == mvcc::NO_XMAX) {
                        emit(LoggedOp::IndexImageEntry {
                            txn: synthetic_txn,
                            index: *id,
                            row_id: *row_id,
                            key: key.clone(),
                        })?;
                    }
                }
            }
        }
        // These four families live in `HashMap`s; emit them in a stable key order so the image is
        // byte-deterministic across runs (replay is order-insensitive for them, but a
        // reproducible image is worth having for diffing and DST).
        let mut sorted_constraints: Vec<_> = cat.constraints.iter().collect();
        sorted_constraints.sort_by_key(|(table, _)| **table);
        for (table, uniques) in sorted_constraints {
            if !cat.table_is_durable(*table) {
                continue;
            }
            for u in uniques {
                emit(LoggedOp::AddUnique {
                    txn: synthetic_txn,
                    table: *table,
                    index: u.index,
                    name: u.name.clone(),
                    columns: u.columns.clone(),
                    primary: u.primary,
                    nulls_not_distinct: u.nulls_not_distinct,
                })?;
            }
        }
        let mut sorted_checks: Vec<_> = cat.checks.iter().collect();
        sorted_checks.sort_by_key(|(table, _)| **table);
        for (table, checks) in sorted_checks {
            if !cat.table_is_durable(*table) {
                continue;
            }
            for c in checks {
                emit(LoggedOp::AddCheck {
                    txn: synthetic_txn,
                    table: *table,
                    name: c.name.clone(),
                    expr: c.expr.clone(),
                })?;
            }
        }
        let mut sorted_fks: Vec<_> = cat.foreign_keys.values().collect();
        sorted_fks.sort_by(|a, b| a.name.cmp(&b.name));
        for fk in sorted_fks {
            if !(cat.table_is_durable(fk.child_table) && cat.table_is_durable(fk.parent_table)) {
                continue;
            }
            emit(LoggedOp::AddFk {
                txn: synthetic_txn,
                name: fk.name.clone(),
                child_table: fk.child_table,
                child_columns: fk.child_columns.clone(),
                parent_table: fk.parent_table,
                parent_index: fk.parent_index,
                child_index: fk.child_index,
                on_delete: fk.on_delete,
                on_update: fk.on_update,
            })?;
        }
        // Only stats for tables that still exist go into the image — a safety net so an orphaned
        // stats entry (from any cause, not only the drop path above) can never become a permanent,
        // per-checkpoint-re-emitted fixture that grows the image without bound.
        let mut sorted_stats: Vec<_> = cat
            .stats
            .iter()
            .filter(|(id, _)| cat.tables.contains_key(id) && cat.table_is_durable(**id))
            .collect();
        sorted_stats.sort_by_key(|(table, _)| **table);
        for (table, stats) in sorted_stats {
            emit(LoggedOp::SetStats {
                txn: synthetic_txn,
                table: *table,
                stats: stats.clone(),
            })?;
        }
        let mut sorted_seqs: Vec<_> = seqs.sequences.iter().collect();
        sorted_seqs.sort_by_key(|(id, _)| **id);
        for (id, seq) in sorted_seqs {
            emit(LoggedOp::SeqCreate {
                id: *id,
                def: seq.def.clone(),
            })?;
            // The image resumes the sequence after what its log reserved, as recovery would.
            if let Some(value) = seq.reserved.or(seq.current) {
                emit(LoggedOp::SeqSet { id: *id, value })?;
            }
        }
        sink(&WalRecord::CommitTxn {
            txn: TxnId(synthetic_txn),
            unix_ms: stamp,
        })
    }

    /// Queue the overflow chain pages `retired` released, if any, for purge to free once `txn`
    /// is settled: a reader that began before then may still hold the stub that named them.
    fn retire_pages(&self, txn: u64, retired: crate::tree::Retired) -> Result<()> {
        if retired.0.is_empty() {
            return Ok(());
        }
        self.retired
            .lock()
            .map_err(|_| poisoned())?
            .push(RetiredPages {
                txn,
                pages: retired.0,
            });
        Ok(())
    }

    /// The first page id never handed out: the number of pages a physical image carries.
    pub fn page_count(&self) -> u64 {
        self.store.page_count()
    }

    /// Bytes of resident pages that differ from the last image (they leave memory only by
    /// spilling).
    pub fn dirty_page_bytes(&self) -> u64 {
        self.store.dirty_bytes()
    }

    /// Rename the complete image at `tmp` over `named` and back the store with its pages, which
    /// lie in `dir`. The store releases the image being replaced across the rename (a platform
    /// may refuse to replace an open file) and gets it back if the rename fails.
    ///
    /// `new_segment` is the segment this checkpoint wrote: it is removed when the rename fails
    /// (no image names it), and never once the rename succeeded, since the published image
    /// then reads from it even if a later step fails.
    fn publish_image(
        &self,
        tmp: &Path,
        named: &Path,
        dir: &Path,
        pages: ImagePages,
        new_segment: Option<&str>,
    ) -> Result<()> {
        // Where the platform keeps an open file valid across a rename, open the new pages
        // before it, so a failure to open cannot leave the store without its pages afterwards.
        // Before the rename nothing names the new image or segment: a failure leaves neither.
        let discard = || {
            let _ = std::fs::remove_file(tmp);
            if let Some(name) = new_segment {
                let _ = std::fs::remove_file(crate::store::segment_path(dir, name));
            }
        };
        #[cfg(unix)]
        let early = match open_page_file(tmp, dir, pages, self.data_key.clone()) {
            Ok(pages) => Some(pages),
            Err(e) => {
                discard();
                return Err(e);
            },
        };
        #[cfg(not(unix))]
        let (early, pages): (Option<PageFile>, ImagePages) = (None, pages);
        let previous = match self.store.detach() {
            Ok(previous) => previous,
            Err(e) => {
                discard();
                return Err(e);
            },
        };
        // A platform that refuses to replace an open file gets the old one closed first; it is
        // reopened from the same files if the rename fails.
        #[cfg(not(unix))]
        let previous = previous.map(|pages| pages.reopen_spec());
        if let Err(e) = std::fs::rename(tmp, named) {
            discard();
            // The old image is still in place and still the published one: keep serving from
            // it, leaving every page that changed since it was taken dirty.
            if let Some(previous) = previous {
                #[cfg(not(unix))]
                let previous = previous.open()?;
                self.store.reattach(previous)?;
            }
            return Err(io_from_to("rename", tmp, named)(e));
        }
        #[cfg(unix)]
        let pages = early;
        #[cfg(not(unix))]
        let pages = match early {
            Some(pages) => pages,
            None => open_page_file(named, dir, pages, self.data_key.clone())?,
        };
        #[cfg(unix)]
        let Some(pages) = pages else {
            return Err(Error::Io(std::io::Error::other(
                "nusadb-btree: the new image's pages were not opened",
            )));
        };
        self.store.attach(pages)?;
        // Every resident page is clean now: shrink the cache back under its bound at once
        // rather than at the next page load.
        self.store.trim()?;
        Ok(())
    }

    /// Publish the image written at `tmp` for `plan` (see [`publish_image`](Self::publish_image))
    /// and return the segments it reads from.
    fn publish_plan(
        &self,
        tmp: &Path,
        named: &Path,
        dir: &Path,
        page_count: u64,
        live: Vec<u64>,
        plan: SegmentPlan,
    ) -> Result<Vec<String>> {
        let names = plan.names.clone();
        let new_segment = plan.new_name;
        let pages = ImagePages {
            page_count,
            directory: live,
            checksums: plan.checksums,
            layout: PageLayout::Segments {
                names: plan.names,
                locations: plan.locations,
            },
        };
        self.publish_image(tmp, named, dir, pages, new_segment.as_deref())?;
        Ok(names)
    }

    /// Decide what the next image reads from: every live page the current image holds unchanged
    /// keeps its segment and slot, and the rest go to one new segment. All pages are written afresh
    /// (a `-full` segment) when `rewrite_all` asks for it, when the current image has no segments,
    /// or when the segments still named would hold more than twice the live pages, so dead pages
    /// stay bounded. When there would be more than [`MAX_IMAGE_SEGMENTS`] segments, the live pages
    /// of the smallest ones go to the new segment as well, until the image names
    /// [`MERGED_IMAGE_SEGMENTS`], so open files stay bounded at a cost of what is merged rather
    /// than the whole database.
    fn plan_segments(
        &self,
        live: &[u64],
        covered_lsn: u64,
        dir: &Path,
        rewrite_all: bool,
    ) -> Result<SegmentPlan> {
        let mut carried = self.store.carried_locations(live)?;
        let current = self.store.image_segments()?;
        // The current image's segments still named, by their index in its list.
        let mut kept_indexes: Vec<u32> = carried
            .iter()
            .flatten()
            .map(|c| c.segment)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let names_of = |indexes: &[u32]| -> Vec<String> {
            indexes
                .iter()
                .filter_map(|&i| current.get(i as usize).and_then(|(name, _)| name.clone()))
                .collect()
        };
        let mut kept = names_of(&kept_indexes);
        let changed = carried.iter().filter(|c| c.is_none()).count() as u64;
        let kept_slots: u64 = kept_indexes
            .iter()
            .filter_map(|&i| current.get(i as usize).map(|(_, slots)| *slots))
            .sum();
        let live_count = live.len() as u64;
        let full = rewrite_all
            || kept.is_empty()
            || kept.len() != kept_indexes.len()
            || kept_slots.saturating_add(changed)
                > live_count.saturating_mul(2).saturating_add(1024);
        if full {
            carried.fill(None);
            kept.clear();
        } else if kept.len() + usize::from(changed > 0) > MAX_IMAGE_SEGMENTS {
            merge_smallest_segments(&mut carried, &mut kept_indexes);
            kept = names_of(&kept_indexes);
        }
        let to_write: Vec<usize> = carried
            .iter()
            .enumerate()
            .filter_map(|(n, c)| c.is_none().then_some(n))
            .collect();
        let new_name = if to_write.is_empty() {
            None
        } else {
            Some(new_segment_name(
                covered_lsn,
                full,
                dir,
                self.wal_archive.as_deref(),
            ))
        };
        let too_many = || {
            Error::Io(std::io::Error::other(
                "nusadb-btree: an image cannot name that many segments or pages",
            ))
        };
        // Old index in the current image to index in the new one.
        let index_of: HashMap<u32, u32> = kept_indexes
            .iter()
            .enumerate()
            .map(|(n, &old)| u32::try_from(n).map(|new| (old, new)))
            .collect::<std::result::Result<_, _>>()
            .map_err(|_| too_many())?;
        let new_index = u32::try_from(kept.len()).map_err(|_| too_many())?;
        let mut locations = Vec::with_capacity(live.len());
        let mut checksums = Vec::with_capacity(live.len());
        let mut next_slot: u32 = 0;
        for c in &carried {
            if let Some(c) = c {
                let segment = index_of.get(&c.segment).copied().ok_or_else(|| {
                    Error::Io(std::io::Error::other(
                        "nusadb-btree: a carried page names a segment the plan does not keep",
                    ))
                })?;
                locations.push(crate::store::Location {
                    segment,
                    slot: c.slot,
                });
                checksums.push(c.checksum);
            } else {
                locations.push(crate::store::Location {
                    segment: new_index,
                    slot: next_slot,
                });
                next_slot = next_slot.checked_add(1).ok_or_else(|| {
                    Error::Io(std::io::Error::other(
                        "nusadb-btree: too many pages for one segment",
                    ))
                })?;
                checksums.push(0); // filled in when the page is written
            }
        }
        let mut names = kept;
        if let Some(name) = &new_name {
            names.push(name.clone());
        }
        Ok(SegmentPlan {
            names,
            locations,
            checksums,
            to_write,
            new_name,
        })
    }

    /// Write the pages `plan` does not carry into its new segment, fsynced before any image can
    /// name it, and record their checksums in the plan. Each page copy drops its rows' undo
    /// links: they index this process's version arena, and with no transaction active no reader
    /// needs an older version.
    fn write_new_segment(&self, dir: &Path, live: &[u64], plan: &mut SegmentPlan) -> Result<()> {
        let Some(name) = &plan.new_name else {
            return Ok(());
        };
        std::fs::create_dir_all(dir).map_err(io_at("create the directory", dir))?;
        // The directory's own entry must be durable before an image can name what is in it.
        if let Some(parent) = dir.parent() {
            sync_dir(parent)?;
        }
        let path = crate::store::segment_path(dir, name);
        let ids: Vec<u64> = plan
            .to_write
            .iter()
            .filter_map(|&n| live.get(n).copied())
            .collect();
        let mut out = std::io::BufWriter::with_capacity(
            1 << 20,
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(io_at("create", &path))?,
        );
        let checksums = match self.data_key.as_deref() {
            Some(key) => self.store.write_sealed_pages_to(
                &mut out,
                &ids,
                &crate::node::clear_undo_links,
                key,
                name,
            ),
            None => self
                .store
                .write_pages_to(&mut out, &ids, &crate::node::clear_undo_links),
        }
        .map_err(err_at("write", &path))?;
        let file = out
            .into_inner()
            .map_err(|e| io_at("write", &path)(e.into_error()))?;
        file.sync_all().map_err(io_at("sync", &path))?;
        sync_dir(dir)?;
        for (&n, crc) in plan.to_write.iter().zip(checksums) {
            if let Some(slot) = plan.checksums.get_mut(n) {
                *slot = crc;
            }
        }
        Ok(())
    }

    /// Whether pages changed since the last checkpoint fill half the resident ceiling or more:
    /// a checkpoint makes them clean again before writes run out of room. Always `false`
    /// without a ceiling.
    pub fn page_cache_needs_checkpoint(&self) -> bool {
        !self.store.can_spill()
            && self
                .max_total_resident_bytes
                .is_some_and(|limit| self.store.dirty_bytes().saturating_mul(2) >= limit)
    }

    /// Ask for the disk space of dead pages back: the next checkpoint writes every live page into
    /// one new segment, whatever its usual rules would carry, and the checkpoint after it removes
    /// the segments the rewrite replaced (they stay one checkpoint longer for a copy of the
    /// replaced image, as every replaced segment does). Kept in memory only: a restart forgets the
    /// request. A no-op for the in-memory engine.
    pub fn request_full_rewrite(&self) {
        if self.wal.is_some() {
            self.full_rewrite
                .store(FULL_REWRITE_REQUESTED, Ordering::Release);
        }
    }

    /// Whether a checkpoint is due for a [`request_full_rewrite`](Self::request_full_rewrite):
    /// the rewrite itself, or the checkpoint after it that removes the replaced segments.
    pub fn full_rewrite_pending(&self) -> bool {
        self.full_rewrite.load(Ordering::Acquire) != NO_FULL_REWRITE
    }

    /// Bytes of changed pages held in the spill file (they leave it at the next checkpoint).
    pub fn spilled_page_bytes(&self) -> u64 {
        self.store.spilled_bytes()
    }

    /// How many pages `table`'s rows take: its tree, overflow chains included, without its
    /// indexes. `None` for a table that does not exist, and for one whose count a checkpoint cut
    /// short (see below).
    ///
    /// Every page of the tree is read, so the cost is that of reading the table's pages once
    /// (without decoding its rows), and pages it loads may evict others from the cache. The walk
    /// goes in pieces of 256 pages, each under the reclamation gate and none
    /// under the catalog, so writers and scans wait at most for one piece, not for the table. The
    /// count is approximate: a table written while it is counted gives a count from somewhere in
    /// between. A table dropped meanwhile gives `None`, and so does one truncated meanwhile, since
    /// truncation drops the table and creates it again under a new id. Between pieces
    /// the walk gives way to a checkpoint: once the engine holds new transactions back for one
    /// ([`admission_paused`](nusadb_core::StorageEngine::admission_paused)) it stops and returns
    /// `None`, so the caller's transaction can end and let the checkpoint run.
    ///
    /// # Errors
    /// Page-store errors; a malformed page.
    pub fn table_page_count(&self, table: nusadb_core::TableId) -> Result<Option<u64>> {
        self.ensure_healthy()?;
        let mut walked: Option<(nusadb_core::PageId, PageWalk)> = None;
        let mut total = 0_u64;
        loop {
            if self.admission_paused_flag.load(Ordering::Acquire) {
                return Ok(None);
            }
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            let Some(t) = cat.tables.get(&table.0) else {
                return Ok(None);
            };
            let root = t.root_id();
            // A tree's own pages are freed only with the whole tree, once its table is dropped,
            // and table ids are never reused, so the pages a paused walk points at are still this
            // table's while the id resolves: no generation is needed to tell an old tree from a
            // new one. The root moves only when it splits; the walk then starts again from the new
            // root rather than reason about which pages it has already counted.
            let mut walk = match walked {
                Some((walked_root, walk)) if walked_root == root => walk,
                _ => {
                    total = 0;
                    PageWalk::new(root)
                },
            };
            // Taken before the catalog is let go: purge frees a dropped tree's pages and retired
            // overflow chains only under the gate's write side, so nothing this piece reads is
            // freed under it.
            let gate = self.reclaim.read()?;
            drop(cat);
            total +=
                ClusteredTree::open(&*self.store, root).count_pages(&mut walk, PAGE_COUNT_BATCH)?;
            drop(gate);
            #[cfg(test)]
            PAGE_COUNT_PIECES.with(|n| n.set(n.get() + 1));
            self.reclaim.let_writers_in();
            if walk.is_done() {
                return Ok(Some(total));
            }
            walked = Some((root, walk));
        }
    }

    /// How many pages `index`'s entries take right now: its entry tree and its row-to-key tree.
    /// Entries too large for a page, kept in memory, are not counted. `None` for an index that does
    /// not exist or keeps no pages (a vector index).
    ///
    /// Only the trees' upper levels are read, so the cost is a small fraction of the index.
    ///
    /// # Errors
    /// Page-store errors; a malformed page.
    pub fn index_page_count(&self, index: nusadb_core::IndexId) -> Result<Option<u64>> {
        self.ensure_healthy()?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let Some(state) = cat.indexes.get(&index.0) else {
            return Ok(None);
        };
        // The catalog is held over the walk, which reads only upper levels: an index dropped
        // meanwhile cannot free its pages under it.
        let data = Arc::clone(&state.data);
        let pages = data
            .read()
            .map_err(|_| poisoned())?
            .pages(&self.store)?
            .len();
        drop(cat);
        Ok(Some(pages as u64))
    }

    /// Page slots currently on the store's free list: every page a drop, a rollback, purge or a
    /// retired overflow chain handed back and nothing has reused yet. Observability for tests.
    pub fn free_pages(&self) -> Result<usize> {
        self.store.free_pages()
    }

    /// The current byte length of the durable log on disk: how much write history a restart
    /// would replay, and the quantity a runtime checkpoint policy compares against its threshold.
    /// Frames still sitting in the writer's append buffer are not counted; that is at most one
    /// buffer behind, noise at the megabyte thresholds such a policy uses.
    ///
    /// `None` for the in-memory engine, which has no log.
    pub fn wal_len(&self) -> Result<Option<u64>> {
        let Some(wal_mutex) = &self.wal else {
            return Ok(None);
        };
        let wal = wal_mutex.lock().map_err(|_| poisoned())?;
        Ok(Some(wal.writer.get_ref().metadata()?.len()))
    }

    /// [`checkpoint`](Self::checkpoint) for an engine that never goes quiet on its own: pause
    /// admission of new transactions, wait up to `max_wait` for the running ones to end, take the
    /// checkpoint on the drained engine, and resume. The checkpoint itself is the same gated code;
    /// nothing here adds a second durability path.
    ///
    /// New `begin` calls block for at most `max_wait` plus the checkpoint's own duration.
    /// Transactions already running are never touched, so a client sitting inside an open
    /// transaction keeps the engine from draining: after `max_wait` the attempt gives up with
    /// [`CheckpointOutcome::StillBusy`], admission resumes, and nothing has been written. The
    /// in-memory engine reports the same unsupported error as the plain call, before pausing.
    pub fn checkpoint_with_admission_pause(&self, max_wait: Duration) -> Result<CheckpointOutcome> {
        if self.wal.is_none() {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "nusadb-btree: the in-memory engine has no log to checkpoint",
            )));
        }
        let (_resume, still_active, waited) = self.hold_admission_until_quiet(max_wait)?;
        if still_active > 0 {
            return Ok(CheckpointOutcome::StillBusy {
                active: still_active,
                waited,
            });
        }
        // Between releasing `txns` and the checkpoint re-taking it, only `begin` could grow the
        // active set, and `begin` is paused: the checkpoint's own quiescence check passes.
        self.checkpoint()?;
        Ok(CheckpointOutcome::Done { waited })
    }

    /// A standby commits nothing of its own: a transaction that wrote is rolled back here,
    /// exactly like a conflict, so its rows never reach the log the primary's history fills.
    /// A read-only transaction, or any transaction on a primary, passes with the commit gate
    /// handed back.
    fn refuse_standby_write<'g>(
        &self,
        txn: TxnId,
        gate: std::sync::MutexGuard<'g, ()>,
    ) -> Result<std::sync::MutexGuard<'g, ()>> {
        if !self.is_standby() {
            return Ok(gate);
        }
        let state = {
            let mut t = self.txns.lock().map_err(|_| poisoned())?;
            if t.txns.get(&txn.0).is_none_or(|s| s.undo.is_empty()) {
                return Ok(gate);
            }
            t.txns.remove(&txn.0).ok_or_else(|| unknown_txn(txn))?
        };
        drop(gate);
        self.abort(txn, state);
        Err(Error::ReadOnly(
            "this server is a standby; writes are refused until it is promoted".to_owned(),
        ))
    }

    /// Hold new transactions and wait up to `max_wait` for the running ones to end. Returns the
    /// guard that resumes admission when dropped, how many transactions were still active when
    /// the wait ended (zero: the engine is quiet and stays so while the guard lives), and how
    /// long the wait took.
    fn hold_admission_until_quiet(
        &self,
        max_wait: Duration,
    ) -> Result<(AdmissionPause<'_>, usize, Duration)> {
        let started = Instant::now();
        // A budget the clock cannot represent is treated as the largest one it can.
        let deadline = started
            .checked_add(max_wait)
            .unwrap_or_else(|| started + Duration::from_hours(1));
        // Only the `txns` lock is held while waiting, and the wait releases it: committers and
        // aborters (which take `txns` after their own higher-ranked locks) proceed and wake us.
        // The guard that counts this pause out again is armed before counting in, so no exit
        // path below can leave admission held (a decrement with nothing counted in is a no-op).
        let resume = AdmissionPause(self);
        let still_active = {
            let mut t = self.txns.lock().map_err(|_| poisoned())?;
            t.admission_paused += 1;
            self.admission_paused_flag.store(true, Ordering::Release);
            loop {
                // A prepared transaction waits for no one, and the checkpoint carries it.
                if t.running() == 0 {
                    break 0;
                }
                let now = Instant::now();
                if now >= deadline {
                    break t.running();
                }
                let (guard, _) = self
                    .txn_ended
                    .wait_timeout(t, deadline - now)
                    .map_err(|_| poisoned())?;
                t = guard;
            }
        };
        Ok((resume, still_active, started.elapsed()))
    }

    /// Fold the whole committed state into an on-disk image and truncate the log — so the next
    /// recovery replays the image plus only the records written after it, and the data
    /// directory stops growing with write history.
    ///
    /// Stop-the-world: every domain is locked for the duration and the engine must be fully
    /// quiesced — any active transaction refuses the checkpoint (its already-logged operations
    /// would be truncated away while its commit marker lands after, silently losing the
    /// transaction). A prepared transaction does not: the image carries it (see `prepared`). The
    /// in-memory engine (no log) also refuses.
    ///
    /// The durability order is load-bearing and must never be reordered:
    ///
    /// 1. the image is written to `<wal>.ckpt.tmp` and **fsynced**;
    /// 2. it is atomically **renamed** to `<wal>.ckpt` — only now does an image exist;
    /// 3. only then is the log **truncated** to zero.
    ///
    /// A crash before (2) leaves the old world (full log; the stale tmp is removed at open); a
    /// crash between (2) and (3) leaves the image plus the full log, and recovery skips every
    /// log record at or before the image's watermark; a crash during (3) leaves either state.
    /// The LSN counter is *not* reset by the truncation, so post-checkpoint records always
    /// sort after the watermark.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "every guard IS the stop-the-world quiesce: all four must be held until the log \
                  truncate completes, or a transaction could slip in between the image and the \
                  truncate and be silently dropped"
    )]
    pub fn checkpoint(&self) -> Result<()> {
        self.checkpoint_stamped(unix_time_ms())
    }

    /// Copy this database, as of its newest checkpoint image, to the database at `out_wal`: the
    /// image, the page segments it reads from and the data format file, which is everything a
    /// database needs to open. Nothing of the live database is changed and no transaction waits.
    /// `out_wal`'s directory must hold no database yet.
    ///
    /// The image and its segments are hard links where the file system allows (neither is ever
    /// rewritten: an image is only replaced by a rename) and copies otherwise, so a checkpoint
    /// publishing a newer image meanwhile cannot change the copy, and the segments it reads from
    /// stay on disk until the copy is done. What committed after that image is in
    /// the log only and is not part of the copy; checkpoint first for a copy that is current.
    ///
    /// # Errors
    /// Refused for the in-memory engine, for a database with no checkpoint image yet, and when
    /// `out_wal` already holds a database; propagates I/O errors.
    pub fn backup_into(&self, out_wal: &Path) -> Result<BackupInfo> {
        let refuse =
            |msg: String| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg));
        let Some(wal_mutex) = &self.wal else {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "nusadb-btree: the in-memory engine has nothing on disk to back up",
            )));
        };
        let wal = wal_mutex.lock().map_err(|_| poisoned())?.path.clone();
        if out_wal.exists() || ckpt_path(out_wal).exists() {
            return Err(refuse(format!(
                "nusadb-btree: {} already holds a database; back up into an empty directory",
                out_wal.display()
            )));
        }
        if let Some(dir) = out_wal.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir).map_err(io_at("create the directory", dir))?;
        }
        // Pin the segments first, then link (or copy) the image: whichever image is newest by
        // then, its segments stay until the pin is released.
        *self.backups.lock().map_err(|_| poisoned())? += 1;
        let release = BackupPin(&self.backups);
        if !ckpt_path(&wal).exists() {
            return Err(refuse(format!(
                "nusadb-btree: the database at {} has no checkpoint image yet; run a checkpoint \
                 first",
                wal.display()
            )));
        }
        let scratch = ckpt_tmp_path(out_wal);
        // Never write through a leftover scratch file: it may be a link to a live image.
        match std::fs::remove_file(&scratch) {
            Ok(()) => {},
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => return Err(io_at("remove", &scratch)(e)),
        }
        let copied: Result<BackupInfo> = (|| {
            // An image is only ever replaced by a rename, never rewritten, so a hard link is a
            // stable copy of whichever image is current, and holds no handle a checkpoint's rename
            // could trip over (a platform may refuse to replace an open file). Across file
            // systems the image is copied instead.
            let live_image = ckpt_path(&wal);
            if std::fs::hard_link(&live_image, &scratch).is_err() {
                let mut image = File::open(&live_image).map_err(io_at("open", &live_image))?;
                let mut out = File::create(&scratch).map_err(io_at("create", &scratch))?;
                std::io::copy(&mut image, &mut out).map_err(io_from_to(
                    "copy",
                    &live_image,
                    &scratch,
                ))?;
                out.sync_all().map_err(io_at("sync", &scratch))?;
            }
            let contents = read_checkpoint_image(&scratch, self.data_key.as_deref())?;
            let names = match &contents.pages {
                Some(ImagePages {
                    layout: PageLayout::Segments { names, .. },
                    ..
                }) => names.clone(),
                _ => Vec::new(),
            };
            link_segments(&pages_dir(&wal), &names, &pages_dir(out_wal))?;
            if self.data_key.is_some() {
                crate::crypt::copy_envelope(
                    &crate::crypt::envelope_path(&wal),
                    &crate::crypt::envelope_path(out_wal),
                )?;
            }
            crate::format::write_format(out_wal, self.data_format())?;
            let image = ckpt_path(out_wal);
            std::fs::rename(&scratch, &image).map_err(io_from_to("rename", &scratch, &image))?;
            if let Some(dir) = out_wal.parent().filter(|d| !d.as_os_str().is_empty()) {
                sync_dir(dir)?;
            }
            Ok(BackupInfo {
                covered_lsn: contents.covered_lsn,
                image_unix_ms: image_commit_time(&contents.records),
                segments: names.len(),
            })
        })();
        drop(release);
        if copied.is_err() {
            let _ = std::fs::remove_file(&scratch);
            let _ = std::fs::remove_dir_all(pages_dir(out_wal));
            let _ = std::fs::remove_file(crate::format::format_path(out_wal));
            let _ = std::fs::remove_file(crate::crypt::envelope_path(out_wal));
        }
        copied
    }

    /// Copy the database at `source` (unencrypted, or encrypted under `source_key`) into a new
    /// database at `out_wal`, encrypted under a new data key sealed with `out_key`. The source is
    /// opened (recovering it as any open does) and checkpointed; the copy is its image with every
    /// page and record sealed, and an empty log. Returns the log position the copy covers.
    ///
    /// This is how an existing database becomes encrypted, and how its data key is replaced.
    /// Nothing of the source changes beyond what opening and checkpointing it does. The copy is
    /// built beside its final name and appears only once complete, when its image is renamed into
    /// place: an interrupted copy leaves a directory that holds no database, which a second run
    /// clears and fills again.
    ///
    /// # Errors
    /// Refused when `out_wal` already holds a database; propagates the source's open and
    /// checkpoint errors and I/O errors.
    pub fn copy_encrypted(
        source: &Path,
        source_key: Option<&MasterKey>,
        out_wal: &Path,
        out_key: &MasterKey,
    ) -> Result<u64> {
        let engine = Self::open_impl(source, RecoveryTarget::Latest, None, false, source_key)?;
        engine.checkpoint()?;
        if let Some(dir) = out_wal.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)?;
        }
        let _out_lock = lock_database(out_wal)?;
        // A copy interrupted after its image was named but before its marker was removed is
        // incomplete all the same, and is written again.
        let interrupted = crate::crypt::incomplete_path(out_wal).exists();
        if !interrupted && (out_wal.exists() || ckpt_path(out_wal).exists()) {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "nusadb-btree: {} already holds a database; copy into an empty directory",
                    out_wal.display()
                ),
            )));
        }
        // What an interrupted copy left (no image names any of it). The marker says the
        // directory is a copy in progress: until it is removed, nothing opens the database.
        let marker = crate::crypt::incomplete_path(out_wal);
        crate::crypt::mark_incomplete(out_wal)?;
        let _ = std::fs::remove_file(out_wal);
        let _ = std::fs::remove_file(ckpt_path(out_wal));
        let _ = std::fs::remove_file(ckpt_tmp_path(out_wal));
        let _ = std::fs::remove_dir_all(pages_dir(out_wal));
        let _ = std::fs::remove_file(crate::crypt::envelope_path(out_wal));
        remove_format_files(out_wal);
        let built = Self::write_encrypted_copy(&engine, source, out_wal, out_key);
        if built.is_err() {
            // The marker stays until this is cleared: a crash in between leaves it, and the
            // next open refuses the directory.
            let _ = std::fs::remove_file(ckpt_path(out_wal));
            let _ = std::fs::remove_file(ckpt_tmp_path(out_wal));
            let _ = std::fs::remove_dir_all(pages_dir(out_wal));
            let _ = std::fs::remove_file(crate::crypt::envelope_path(out_wal));
            remove_format_files(out_wal);
        }
        let covered = built?;
        std::fs::remove_file(&marker)?;
        if let Some(parent) = out_wal.parent().filter(|d| !d.as_os_str().is_empty()) {
            sync_dir(parent)?;
        }
        Ok(covered)
    }

    /// Whether the database at `wal` is a finished encrypted copy under `key`: no
    /// [`incomplete`](crate::crypt::incomplete_path) marker, data format 3 or 5, a key envelope that
    /// opens with `key`, and a sealed checkpoint image that opens with its data key. Nothing is
    /// written.
    ///
    /// # Errors
    /// The envelope opens with another key only, or is damaged; a sealed image that fails to open;
    /// I/O errors.
    pub fn is_finished_encrypted_copy(wal: &Path, key: &MasterKey) -> Result<bool> {
        if crate::crypt::incomplete_path(wal).exists()
            || !ckpt_path(wal).exists()
            || !crate::format::read_format(wal)?.is_some_and(crate::format::is_encrypted_format)
        {
            return Ok(false);
        }
        match crate::crypt::check_database(wal, Some(key))? {
            KeyCheck::Encrypted(data) => {
                read_checkpoint_image(&ckpt_path(wal), Some(&data))?;
                Ok(true)
            },
            KeyCheck::Plain | KeyCheck::New => Ok(false),
        }
    }

    /// The body of [`copy_encrypted`](Self::copy_encrypted), with the source checkpointed.
    fn write_encrypted_copy(
        engine: &Self,
        source: &Path,
        out_wal: &Path,
        out_key: &MasterKey,
    ) -> Result<u64> {
        let contents = read_checkpoint_image(&ckpt_path(source), engine.data_key.as_deref())?;
        let covered_lsn = contents.covered_lsn;
        let (page_count, live) = contents
            .pages
            .as_ref()
            .map_or((0, Vec::new()), |p| (p.page_count, p.directory.clone()));
        let pages = contents
            .pages
            .map(|p| {
                open_page_file(
                    &ckpt_path(source),
                    &pages_dir(source),
                    p,
                    engine.data_key.clone(),
                )
            })
            .transpose()?;
        let key = DataKey::create(&crate::crypt::envelope_path(out_wal), out_key)?;
        let dir = pages_dir(out_wal);
        let mut plan = SegmentPlan {
            names: Vec::new(),
            locations: Vec::with_capacity(live.len()),
            checksums: Vec::with_capacity(live.len()),
            to_write: Vec::new(),
            new_name: None,
        };
        if let Some(pages) = &pages
            && !live.is_empty()
        {
            std::fs::create_dir_all(&dir)?;
            let name = new_segment_name(covered_lsn, true, &dir, None);
            let mut out = std::io::BufWriter::with_capacity(
                1 << 20,
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(crate::store::segment_path(&dir, &name))?,
            );
            let mut sealed = Vec::with_capacity(crate::crypt::SEALED_PAGE_SIZE);
            for (n, &id) in live.iter().enumerate() {
                let slot = u32::try_from(n).map_err(|_| {
                    Error::Io(std::io::Error::other(
                        "nusadb-btree: too many pages for one segment",
                    ))
                })?;
                let page = pages.read(id)?;
                sealed.clear();
                key.seal_page(id, slot, &name, &page, &mut sealed)?;
                std::io::Write::write_all(&mut out, &sealed)?;
                plan.locations
                    .push(crate::store::Location { segment: 0, slot });
                plan.checksums.push(crc32fast::hash(&page));
            }
            let file = out.into_inner().map_err(|e| Error::Io(e.into_error()))?;
            file.sync_all()?;
            sync_dir(&dir)?;
            plan.names.push(name);
        }
        let tmp = ckpt_tmp_path(out_wal);
        let mut file =
            std::io::BufWriter::with_capacity(1 << 20, crate::crypt::create_fresh(&tmp)?);
        write_sealed_directory(&mut file, covered_lsn, page_count, &live, &plan, &key)?;
        let file = file.into_inner().map_err(|e| Error::Io(e.into_error()))?;
        let mut writer = WalWriter::new(file).with_seal(key.image_seal(covered_lsn));
        for record in &contents.records {
            writer.append(record)?;
        }
        writer.flush()?;
        writer.get_mut().sync_all()?;
        drop(writer);
        // The copy holds the same indexes and tables, so it keeps a format that says their
        // names repeat or their `json` values may be kept as text.
        let format = if engine.schema_type_names.load(Ordering::Acquire) {
            crate::format::ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION
        } else if engine.json_text.load(Ordering::Acquire) {
            crate::format::ENCRYPTED_JSON_TEXT_FORMAT_VERSION
        } else if engine.schema_index_names.load(Ordering::Acquire) {
            crate::format::ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION
        } else {
            crate::format::ENCRYPTED_FORMAT_VERSION
        };
        crate::format::write_format(out_wal, format)?;
        // The image last: with it, the directory holds the database.
        std::fs::rename(&tmp, ckpt_path(out_wal))?;
        if let Some(parent) = out_wal.parent().filter(|d| !d.as_os_str().is_empty()) {
            sync_dir(parent)?;
        }
        Ok(covered_lsn)
    }

    /// [`checkpoint`](Self::checkpoint) with the image's commit marker stamped `stamp` rather
    /// than the clock: the time of the state the image holds, when that is not now.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "every guard IS the stop-the-world quiesce: all four must be held until the log \
                  truncate completes, or a transaction could slip in between the image and the \
                  truncate and be silently dropped"
    )]
    fn checkpoint_stamped(&self, stamp: u64) -> Result<()> {
        // Never after a storage error interrupted a change: the image would make memory that
        // may disagree with the log the durable truth.
        self.ensure_healthy()?;
        // Free the pages of settled dropped trees and retired overflow chains first, so they
        // stay out of the image instead of riding it until a later purge. Only that cheap tail
        // of a purge runs here, not the row sweep. Best effort: the image is correct either
        // way, only larger.
        if let Err(e) = self.reclaim_settled_pages() {
            tracing::warn!(error = %e, "page reclamation before a checkpoint failed; checkpointing anyway");
        }
        // Rank order: commit_gate -> catalog(write) -> txns -> seqs -> wal.
        let _gate = self.commit_gate.lock().map_err(|_| poisoned())?;
        let cat = self.catalog.write().map_err(|_| poisoned())?;
        // A prepared transaction may wait indefinitely, so it cannot hold a checkpoint off the
        // way a running one does. Its changes are taken out of memory for the length of the
        // image, which then holds the committed state only, and the image carries the
        // transaction itself as its prepare records (see `prepared`). Refused here, before
        // anything changes, while a transaction still runs.
        let parked = self.park_prepared(&cat)?;
        let written = self.checkpoint_quiesced(&cat, stamp, &parked);
        // Whatever the image's fate, the prepared transactions come back exactly as they were:
        // the log or the new image still holds them. A failure here leaves memory without them,
        // so it stops the engine and a restart rebuilds them from disk.
        let restored = self.unpark_prepared(&cat, parked);
        let restored = self.guarded(restored);
        written.and(restored)
    }

    /// The body of [`checkpoint_stamped`](Self::checkpoint_stamped), with the commit gate and the
    /// catalog held and every prepared transaction set aside as `parked`.
    #[allow(
        clippy::significant_drop_tightening,
        clippy::too_many_lines,
        reason = "every guard IS the stop-the-world quiesce: all of them must be held until the \
                  log truncate completes, or a transaction could slip in between the image and the \
                  truncate and be silently dropped"
    )]
    fn checkpoint_quiesced(
        &self,
        cat: &Catalog,
        stamp: u64,
        parked: &[prepared::Parked],
    ) -> Result<()> {
        // Trees and chains still queued for purge (a drop that committed after the reclamation
        // above): the image carries their pages, but nothing will own them after a restart, when
        // the queues are gone. Read here, between the catalog (which every push to the queues
        // needs) and `txns`, as the lock ranks require.
        let queued = self.queued_pages()?;
        let mut txns = self.txns.lock().map_err(|_| poisoned())?;
        // Again under the quiesce: a background pass that failed part way while this checkpoint
        // waited for the catalog has stopped the engine by now.
        self.ensure_healthy()?;
        if txns.running() > 0 {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "nusadb-btree: checkpoint requires a quiesced engine, {} transaction(s) \
                     still active",
                    txns.running()
                ),
            )));
        }
        // The image's records ride a synthetic transaction with a fresh id, consumed here so
        // no later live transaction can collide with the image's commit marker.
        // A standby hands its own ids to readers, and those ids lie in the primary's future: an
        // image stamped with one could later meet the primary's abort of the same id, and
        // recovery would drop the image. So a standby stamps its image with the last id it
        // applied, which ended on the primary and can never be reused or rolled back there.
        if self.apply_failed.load(Ordering::Acquire) {
            return Err(Error::Io(std::io::Error::other(
                "nusadb-btree: an earlier apply could not make its records durable; an image now \
                 would hold them under the wrong position. Restart the standby",
            )));
        }
        let synthetic_txn = if self.is_standby() {
            self.last_applied_txn.load(Ordering::Acquire)
        } else {
            let id = txns.next_txn_id;
            txns.next_txn_id += 1;
            id
        };
        let seqs = self.seqs.lock().map_err(|_| poisoned())?;
        let Some(wal_mutex) = &self.wal else {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "nusadb-btree: the in-memory engine has no log to checkpoint",
            )));
        };
        let mut wal = wal_mutex.lock().map_err(|_| poisoned())?;
        let covered_lsn = wal.writer.next_lsn().0.saturating_sub(1);
        // Phase 1: complete image at the scratch path, fsynced before it may earn its name. The
        // records stream straight into the writer as they are produced, so the checkpoint's own
        // memory stays at the writer's buffer whatever the size of the database.
        let tmp = ckpt_tmp_path(&wal.path);
        let named = ckpt_path(&wal.path);
        let dir = pages_dir(&wal.path);
        self.drop_all_dead_ranges(cat)?;
        let mut unowned = self.temporary_pages(cat)?;
        unowned.extend(queued);
        unowned.sort_unstable();
        unowned.dedup();
        let page_count = self.store.page_count();
        let live = self.store.live_ids()?;
        // The segments the image being replaced reads from stay on disk until the checkpoint
        // after this one, so a copy of that image taken just before this checkpoint still finds
        // them.
        let replaced: Vec<String> = self
            .store
            .image_segments()?
            .into_iter()
            .filter_map(|(name, _)| name)
            .collect();
        let rewrite = self.full_rewrite.load(Ordering::Acquire);
        let mut plan =
            self.plan_segments(&live, covered_lsn, &dir, rewrite == FULL_REWRITE_REQUESTED)?;
        let written: Result<()> = (|| {
            self.write_new_segment(&dir, &live, &mut plan)?;
            let mut file =
                std::io::BufWriter::with_capacity(1 << 20, crate::crypt::create_fresh(&tmp)?);
            match self.data_key.as_deref() {
                Some(key) => {
                    write_sealed_directory(&mut file, covered_lsn, page_count, &live, &plan, key)
                        .map_err(err_at("write", &tmp))?;
                },
                None => write_segment_directory(&mut file, covered_lsn, page_count, &live, &plan)
                    .map_err(err_at("write", &tmp))?,
            }
            let file = file
                .into_inner()
                .map_err(|e| io_at("write", &tmp)(e.into_error()))?;
            let mut writer = WalWriter::new(file);
            if let Some(key) = &self.data_key {
                writer = writer.with_seal(key.image_seal(covered_lsn));
            }
            Self::emit_image(cat, &seqs, synthetic_txn, stamp, &unowned, &mut |record| {
                writer
                    .append(record)
                    .map(|_| ())
                    .map_err(err_at("write", &tmp))
            })?;
            // The prepared transactions follow the committed state, each as its prepare
            // records: replay keeps them prepared, or applies them once a later commit marker
            // names them.
            for p in parked {
                for record in p.records() {
                    writer.append(&record).map_err(err_at("write", &tmp))?;
                }
            }
            // Drain the writer's append buffer to the file, then fsync — the image is durable
            // before its rename can make it authoritative.
            writer.flush().map_err(err_at("write", &tmp))?;
            writer.get_mut().sync_all().map_err(io_at("sync", &tmp))?;
            Ok(())
        })();
        if let Err(e) = written {
            // A partial image is never renamed; leave nothing behind for the next open to tidy.
            let _ = std::fs::remove_file(&tmp);
            plan.discard_new(&dir);
            return Err(e);
        }
        // Phase 2: the atomic publish — a named image is complete by construction. Fsync the
        // containing directory so the rename itself is durable before phase 3 destroys the only
        // other copy of the data (a crash after an un-synced rename could otherwise lose both).
        // The store reads pages from the image being replaced; release it across the rename
        // (a platform may refuse to replace an open file) and back the store with the new one.
        // Under the quiesce no page is read in between.
        let names = self.publish_plan(&tmp, &named, &dir, page_count, live, plan)?;
        #[cfg(unix)]
        if let Some(dir) = wal.path.parent()
            && let Ok(dir) = File::open(dir)
        {
            let _ = dir.sync_all();
        }
        // Phase 3: the log prefix the image covers is gone. Drain any frames still buffered in the
        // writer (all ≤ the watermark, so recovery would discard them anyway) so the truncation
        // does not strand them, then rewind the file. The LSN counter is NOT reset, so suffix
        // records stay past the watermark. With an archive configured, the segment about to be
        // truncated and the image just published are kept there first: a failure here leaves
        // image plus full log, which the next open reads correctly, and nothing is archived twice.
        wal.writer.flush().map_err(err_at("write", &wal.path))?;
        if let Some(archive) = &self.wal_archive {
            archive_segments(&dir, &names, archive, covered_lsn)?;
            archive_checkpoint(archive, &wal.path, &named, covered_lsn)?;
        }
        let log = &mut *wal;
        let file = log.writer.get_mut();
        file.set_len(0).map_err(io_at("truncate", &log.path))?;
        file.seek(std::io::SeekFrom::Start(0))
            .map_err(io_at("seek in", &log.path))?;
        file.sync_all().map_err(io_at("sync", &log.path))?;
        // Segments neither this image nor the one it replaced reads from are garbage now, unless
        // a backup is copying them.
        let backups = self.backups.lock().map_err(|_| poisoned())?;
        if *backups == 0 {
            remove_unreferenced_segments(&dir, names.iter().chain(replaced.iter()));
        }
        drop(backups);
        // A request made while this checkpoint ran stays requested.
        let next = match rewrite {
            FULL_REWRITE_REQUESTED => FULL_REWRITE_WRITTEN,
            _ => NO_FULL_REWRITE,
        };
        let _ =
            self.full_rewrite
                .compare_exchange(rewrite, next, Ordering::AcqRel, Ordering::Acquire);
        Ok(())
    }
}

/// What [`BtreeEngine::apply_shipped_segment`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShipOutcome {
    /// The segment held nothing past what was already applied.
    NothingNew,
    /// `records` new records, at positions `first..=last`, were replayed and made durable after
    /// admission was held for `waited`.
    Applied {
        /// Records applied.
        records: usize,
        /// The first position applied.
        first: u64,
        /// The last position applied, now the standby's position.
        last: u64,
        /// How long new transactions were held before the apply began.
        waited: Duration,
    },
    /// `active` transactions were still running when the wait ran out; nothing was applied and
    /// the segment stays due.
    StillBusy {
        /// Transactions still active at the deadline.
        active: usize,
        /// How long new transactions were held before giving up.
        waited: Duration,
    },
}

/// The log segments a primary has archived under `archive` past position `after`.
///
/// Oldest first, each with the position it covers. A read of the archive only: nothing is
/// tidied or moved, since the archive belongs to the primary.
///
/// # Errors
/// Propagates directory read errors.
pub fn shipped_segments_after(
    archive: &Path,
    after: u64,
) -> Result<Vec<(u64, std::path::PathBuf)>> {
    crate::format::check_archive(archive)?;
    let (_, segments) = list_archive_readonly(archive)?;
    Ok(segments
        .into_iter()
        .filter(|&lsn| lsn > after)
        .map(|lsn| (lsn, archive.join(format!("{lsn:020}.log"))))
        .collect())
}

/// The position of the newest image a primary has archived under `archive`, if any.
///
/// # Errors
/// Propagates directory read errors.
pub fn newest_archived_image(archive: &Path) -> Result<Option<u64>> {
    let (images, _) = list_archive_readonly(archive)?;
    Ok(images.last().copied())
}

/// Seed a standby's empty database directory from a primary's archive.
///
/// The newest readable archived image is copied in as the directory's image, so an open of
/// `out_wal` starts at that position and [`BtreeEngine::apply_shipped_segment`] takes it
/// forward from the segments archived after it. Returns the position the image covers.
///
/// # Errors
/// Refused when the directory already holds a log or an image, or when the archive holds no
/// readable image; propagates copy errors.
pub fn seed_standby(archive: &Path, out_wal: &Path) -> Result<u64> {
    seed_standby_with_key(archive, out_wal, None)
}

/// [`seed_standby`] for an archive that may be encrypted.
///
/// The archive's envelope is checked against `master_key` first and copied in with the image, so
/// the standby's database is sealed under the primary's data key.
///
/// # Errors
/// As [`seed_standby`]; an encrypted archive without its key or with another one, or an
/// unencrypted one with a key, is refused before anything is written.
pub fn seed_standby_with_key(
    archive: &Path,
    out_wal: &Path,
    master_key: Option<&MasterKey>,
) -> Result<u64> {
    let refuse =
        |msg: String| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg));
    // Held until the seed is in place: no server may open the database meanwhile.
    if let Some(dir) = out_wal.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).map_err(io_at("create the directory", dir))?;
    }
    let _target_lock = lock_database(out_wal)?;
    if out_wal.exists() || ckpt_path(out_wal).exists() {
        return Err(refuse(format!(
            "nusadb-btree: {} already holds a log or an image; a standby is seeded into an \
             empty database directory",
            out_wal.display()
        )));
    }
    let archive_key = crate::crypt::archive_key(archive, master_key)?;
    // The seeded directory is in the archive's format; opening it upgrades it if that is older.
    let format = crate::format::archive_format(archive)?;
    let (images, _) = list_archive_readonly(archive)?;
    for &lsn in images.iter().rev() {
        let image = archive.join(format!("{lsn:020}.ckpt"));
        if let Ok(names) = image_segment_names(&image) {
            // The envelope, the format, then the segments: an image in place always finds them.
            if archive_key.is_some() {
                crate::crypt::copy_envelope(
                    &crate::crypt::archive_envelope_path(archive),
                    &crate::crypt::envelope_path(out_wal),
                )?;
            }
            crate::format::write_format(out_wal, format)?;
            link_segments(&archive.join(ARCHIVE_PAGES), &names, &pages_dir(out_wal))?;
            copy_file(&image, &ckpt_path(out_wal))?;
            if let Some(dir) = out_wal.parent() {
                sync_dir(dir)?;
            }
            return Ok(lsn);
        }
        tracing::warn!(image = %image.display(), "skipping an unreadable archived image");
    }
    Err(refuse(format!(
        "nusadb-btree: no readable image in {} to seed a standby from",
        archive.display()
    )))
}

/// Make sure the archive at `dir` holds the history of the database at `wal` under the same
/// encryption: an encrypted database's archive carries a copy of its key envelope (written here
/// when the archive holds nothing yet), and an unencrypted database's archive carries none.
fn adopt_archive(dir: &Path, wal: &Path, key: Option<&DataKey>) -> Result<()> {
    let refuse =
        |msg: String| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg));
    let archived = crate::crypt::archive_envelope_path(dir);
    let archived_id = crate::crypt::DataKey::id_at(&archived)?;
    match (key, archived_id) {
        (Some(key), Some(id)) if id == key.id() => Ok(()),
        (Some(_), Some(_)) => Err(refuse(format!(
            "nusadb-btree: the archive {} holds history sealed under another data key; it \
             belongs to another database. Move it aside",
            dir.display()
        ))),
        (Some(_), None) => {
            let holds_history = dir.is_dir() && {
                let (images, segments) = list_archive_readonly(dir)?;
                !images.is_empty() || !segments.is_empty()
            };
            if holds_history {
                return Err(refuse(format!(
                    "nusadb-btree: the archive {} holds unencrypted history and this database is \
                     encrypted; move the archive aside so a new one starts",
                    dir.display()
                )));
            }
            std::fs::create_dir_all(dir).map_err(io_at("create the directory", dir))?;
            crate::crypt::copy_envelope(&crate::crypt::envelope_path(wal), &archived)
        },
        (None, Some(_)) => Err(refuse(format!(
            "nusadb-btree: the archive {} is encrypted and this database is not; move the \
             archive aside so a new one starts",
            dir.display()
        ))),
        (None, None) => Ok(()),
    }
}

/// The archived images and log segments in `dir`, each as its covered log position, sorted,
/// touching nothing.
fn list_archive_readonly(dir: &Path) -> Result<(Vec<u64>, Vec<u64>)> {
    let mut images = Vec::new();
    let mut segments = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(io_at("read the directory", dir))? {
        let path = entry.map_err(io_at("read the directory", dir))?.path();
        let lsn = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<u64>().ok());
        match (lsn, path.extension().and_then(|e| e.to_str())) {
            (Some(lsn), Some("ckpt")) => images.push(lsn),
            (Some(lsn), Some("log")) => segments.push(lsn),
            _ => {},
        }
    }
    images.sort_unstable();
    segments.sort_unstable();
    Ok((images, segments))
}

/// What [`BtreeEngine::checkpoint_with_admission_pause`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointOutcome {
    /// The active set drained within the pause and the checkpoint ran; `waited` is the time
    /// admission was held before the checkpoint started.
    Done {
        /// How long new transactions were held before the checkpoint began.
        waited: Duration,
    },
    /// `active` transactions were still running when the pause budget ran out; admission has
    /// resumed and nothing was written.
    StillBusy {
        /// Transactions still active at the deadline.
        active: usize,
        /// How long new transactions were held before giving up.
        waited: Duration,
    },
}

/// Counts one pausing checkpoint out of admission when dropped, so every exit from it (success,
/// a busy deadline, or an error out of the checkpoint itself) wakes the waiting `begin` calls
/// once no other pause remains.
struct AdmissionPause<'a>(&'a BtreeEngine);

impl Drop for AdmissionPause<'_> {
    fn drop(&mut self) {
        // A poisoned lock here means another thread panicked holding `txns`; the process is
        // already fail-stopping on that path, and there is nothing safer to do than let it.
        if let Ok(mut t) = self.0.txns.lock() {
            t.admission_paused = t.admission_paused.saturating_sub(1);
            if t.admission_paused == 0 {
                self.0.admission_paused_flag.store(false, Ordering::Release);
            }
        }
        self.0.txn_ended.notify_all();
    }
}

/// The tuple bytes of a row's head version, from the bytes its leaf holds: borrowed for an inline
/// row, reassembled from its overflow chain into `scratch` for a chained one. Called only once
/// the header has decided the head is the visible version, so an invisible chained row is never
/// reassembled.
fn head_tuple<'a>(
    tree: &ClusteredTree<'_>,
    row_id: u64,
    stored: &'a [u8],
    overflow: bool,
    scratch: &'a mut Vec<u8>,
) -> Result<&'a [u8]> {
    if overflow {
        tree.materialize_stored_into(stored, true, scratch)?;
        scratch.get(mvcc::META..).ok_or_else(|| corrupt_row(row_id))
    } else {
        stored.get(mvcc::META..).ok_or_else(|| corrupt_row(row_id))
    }
}

/// How far [`BtreeEngine::open_until`] replays the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryTarget {
    /// Everything durable: the ordinary open.
    Latest,
    /// Every record at or before this log position.
    Lsn(u64),
    /// Every commit stamped at or before this moment (milliseconds since the Unix epoch), in
    /// commit order: the first commit stamped later ends the replay, whatever its clock says
    /// about the ones after it.
    Time {
        /// The moment, as milliseconds since the Unix epoch.
        unix_ms: u64,
    },
}

impl RecoveryTarget {
    /// Whether an image covering `covered_lsn`, whose own commit is stamped `image_time`, is
    /// already past this target and so cannot be the base of a replay to it.
    const fn is_before(self, covered_lsn: u64, image_time: u64) -> bool {
        match self {
            Self::Latest => false,
            Self::Lsn(lsn) => covered_lsn > lsn,
            Self::Time { unix_ms } => image_time > unix_ms,
        }
    }

    /// Whether `record` at `lsn` is the first record past this target, ending the replay.
    const fn excludes(self, lsn: u64, record: &WalRecord) -> bool {
        match self {
            Self::Latest => false,
            Self::Lsn(bound) => lsn > bound,
            Self::Time { unix_ms } => {
                matches!(record, WalRecord::CommitTxn { unix_ms: at, .. } if *at > unix_ms)
            },
        }
    }
}

/// The refusal for corruption in the middle of a log: truncating there would silently lose
/// every committed transaction past it.
fn mid_log_hole_error(path: &Path, hole: &nusadb_wal::MidLogHole) -> Error {
    if hole.forged {
        return Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "nusadb-btree: the log record at byte {} of {} fails authentication: it was \
                 altered, or sealed under another data key. Refusing to open; nothing was \
                 changed. Restore the database from a backup or the archive",
                hole.at,
                path.display()
            ),
        ));
    }
    let after = hole.next_valid_at.map_or_else(
        || {
            "no valid record prefix at all (an incompatible/older WAL format, or corruption \
             from the first byte)"
                .to_owned()
        },
        |at| format!("with valid records after it (next at byte {at})"),
    );
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "nusadb-btree: WAL corruption in the MIDDLE of the log at byte {} of {}, {after}; \
             refusing to open (truncating here would silently lose every committed transaction \
             past the corruption). Restore the WAL from a backup or repair it before reopening.",
            hole.at,
            path.display()
        ),
    ))
}

/// What a shipped segment contributes past the position already applied.
struct Shipped {
    /// The positions to append to the standby's own log, all past the applied position.
    positions: Vec<u64>,
    /// The records at those positions.
    records: Vec<WalRecord>,
    /// The records to replay: every record of a transaction whose end marker lies past the
    /// applied position, including its puts at or below it, plus the non-transactional records
    /// past it. A standby's durable log may end between a transaction's puts and its commit
    /// (a crash mid-append), so the position alone would leave those puts behind.
    replay: Vec<WalRecord>,
}

/// Split a shipped segment's records at the position already applied.
fn records_past(records: Vec<(nusadb_core::Lsn, WalRecord)>, applied: u64) -> Shipped {
    let mut ends: HashMap<u64, u64> = HashMap::new();
    for (lsn, record) in &records {
        // A prepare marker ends a transaction's records as a commit does: what follows for it is
        // only its commit or abort marker, in this segment or a later one.
        let ended = match record {
            WalRecord::CommitTxn { txn, .. } | WalRecord::AbortTxn { txn } => Some(txn.0),
            _ => wal::prepare_marker_txn(record),
        };
        if let Some(txn) = ended {
            let end = ends.entry(txn).or_insert(0);
            *end = (*end).max(lsn.0);
        }
    }
    let mut out = Shipped {
        positions: Vec::new(),
        records: Vec::new(),
        replay: Vec::new(),
    };
    for (lsn, record) in records {
        let past = lsn.0 > applied;
        let replay = match &record {
            WalRecord::Put { .. } => match LoggedOp::from_record(&record) {
                Some(op) if !op.is_non_transactional() => {
                    ends.get(&op.txn()).is_some_and(|&end| end > applied)
                },
                _ => past,
            },
            _ => past,
        };
        if replay {
            out.replay.push(record.clone());
        }
        if past {
            out.positions.push(lsn.0);
            out.records.push(record);
        }
    }
    out
}

/// A transaction that begins in a shipped segment ends in it: the primary checkpoints only on
/// a quiet engine. Among the records past the applied position, a put with no ending is a
/// transaction the primary's crash cut off, whose records recovery there kept without a
/// marker; replay skips it, as the primary's own recovery did. Each such transaction is named
/// in the log. (A copy that stopped exactly on a record boundary looks the same at that
/// moment; a later complete copy still applies the transaction whole, since replay takes every
/// record of a transaction whose ending is new.)
fn warn_cut_off_transactions(records: &[WalRecord]) {
    let mut ended: HashSet<u64> = HashSet::new();
    let mut open: HashSet<u64> = HashSet::new();
    for record in records {
        match record {
            WalRecord::CommitTxn { txn, .. } | WalRecord::AbortTxn { txn } => {
                ended.insert(txn.0);
            },
            WalRecord::Put { .. } => {
                if let Some(txn) = wal::prepare_marker_txn(record) {
                    ended.insert(txn);
                } else if let Some(op) = LoggedOp::from_record(record)
                    && !op.is_non_transactional()
                {
                    open.insert(op.txn());
                }
            },
            _ => {},
        }
    }
    for txn in open.iter().filter(|txn| !ended.contains(txn)) {
        tracing::warn!(
            txn,
            "the shipped segment holds a transaction that never ended in it (cut off by a \
             crash on the primary, or a copy that stopped short); its records are skipped \
             unless a later copy ends it"
        );
    }
}

/// Append the applied records to the standby's own log under their primary positions, flushed
/// and fsynced; returns the last position written.
fn append_shipped(
    wal_mutex: &Mutex<Wal>,
    applied: u64,
    positions: &[u64],
    records: &[WalRecord],
) -> Result<u64> {
    let sync = {
        let mut wal = wal_mutex.lock().map_err(|_| poisoned())?;
        for (lsn, record) in positions.iter().zip(records) {
            wal.writer.advance_past(nusadb_core::Lsn(lsn - 1));
            wal.writer.append(record)?;
        }
        wal.writer.flush()?;
        Arc::clone(&wal.sync)
    };
    // The fsync runs off the lock, on the shared handle, like a commit's.
    sync.sync_all()?;
    Ok(positions.last().copied().unwrap_or(applied))
}

/// The highest transaction id the records end (a commit or abort marker), `0` when they end
/// none. A put alone does not count: its transaction may still be aborted later.
fn highest_ended_txn(records: &[WalRecord]) -> u64 {
    records
        .iter()
        .map(|record| match record {
            WalRecord::CommitTxn { txn, .. } | WalRecord::AbortTxn { txn } => txn.0,
            _ => 0,
        })
        .max()
        .unwrap_or(0)
}

/// The time stamped on an image's own commit marker, `None` when the records hold none.
fn image_commit_time(records: &[WalRecord]) -> Option<u64> {
    records.iter().find_map(|r| match r {
        WalRecord::CommitTxn { unix_ms, .. } => Some(*unix_ms),
        _ => None,
    })
}

/// Keep the log segment a checkpoint is about to truncate, and the image it published, in the
/// archive as `<covered lsn>.log` and `<covered lsn>.ckpt`. A file already there under that
/// name is the same segment or image archived by an earlier attempt (a checkpoint that failed
/// after archiving, or one that found nothing new to fold) and is left alone. Everything is
/// durable before this returns, so the truncation that follows never outruns the archive.
fn archive_checkpoint(dir: &Path, log: &Path, image: &Path, covered_lsn: u64) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(io_at("create the directory", dir))?;
    let segment = dir.join(format!("{covered_lsn:020}.log"));
    let logged = std::fs::metadata(log)
        .map_err(io_at("read the metadata of", log))?
        .len();
    if logged > 0 && !segment.exists() {
        // The log is about to be truncated in place, so the segment must be a copy, never a
        // link to it.
        copy_file(log, &segment)?;
    }
    archive_image(image, &dir.join(format!("{covered_lsn:020}.ckpt")))?;
    sync_dir(dir)
}

/// Place the published image at `to`: a hard link when the file system allows (an image is
/// only ever replaced by rename, never rewritten, so the link stays the complete old file),
/// otherwise a copy. An image already at `to` covers the same position, so it is the same
/// state and stays.
fn archive_image(image: &Path, to: &Path) -> Result<()> {
    if to.exists() || std::fs::hard_link(image, to).is_ok() {
        return Ok(());
    }
    copy_file(image, to)
}

/// Copy `from` to `to` through a scratch name, fsynced and renamed into place, so `to` is
/// never seen half written.
fn copy_file(from: &Path, to: &Path) -> Result<()> {
    let scratch = to.with_extension("tmp");
    if cfg!(windows) {
        copy_through_handles(from, &scratch)?;
    } else {
        std::fs::copy(from, &scratch).map_err(io_from_to("copy", from, &scratch))?;
        sync_file(&scratch)?;
    }
    std::fs::rename(&scratch, to).map_err(io_from_to("rename", &scratch, to))?;
    Ok(())
}

/// Copy the bytes of `from` into a new file at `to` ([`crate::crypt::create_fresh`]), durable
/// before this returns: read through a handle that shares the file with every other handle on it,
/// the log writer's included, and written and synced through the new file's own handle.
///
/// This is how Windows copies. The system's copy call, which `std::fs::copy` makes there, is
/// documented to need a source that no handle has open for writing (the live log always has
/// one), and it gives the copy the attributes of its source: a read-only source (an archive kept
/// read-only) makes a read-only copy that Windows then refuses to open for writing or to have
/// renamed over. A copy made here has the attributes of a new file.
fn copy_through_handles(from: &Path, to: &Path) -> Result<()> {
    let mut source = File::open(from).map_err(io_at("open", from))?;
    let mut copy = crate::crypt::create_fresh(to)?;
    std::io::copy(&mut source, &mut copy).map_err(io_from_to("copy", from, to))?;
    copy.sync_all().map_err(io_at("sync", to))?;
    Ok(())
}

/// Make the contents of the file at `path` durable. The file is opened for writing: a handle
/// opened for reading cannot be flushed on every platform.
fn sync_file(path: &Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(io_at("open", path))?
        .sync_all()
        .map_err(io_at("sync", path))?;
    Ok(())
}

/// Make a directory's entries durable, where the platform lets a directory be synced.
fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)
        .map_err(io_at("open the directory", dir))?
        .sync_all()
        .map_err(io_at("sync the directory", dir))?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// The archived images and log segments in `dir`, each as its covered log position, sorted.
fn list_archive(dir: &Path) -> Result<(Vec<u64>, Vec<u64>)> {
    let mut images = Vec::new();
    let mut segments = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(io_at("read the directory", dir))? {
        let path = entry.map_err(io_at("read the directory", dir))?.path();
        let lsn = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<u64>().ok());
        match (lsn, path.extension().and_then(|e| e.to_str())) {
            (Some(lsn), Some("ckpt")) => images.push(lsn),
            (Some(lsn), Some("log")) => segments.push(lsn),
            // A copy that crashed before its rename; nothing reads it.
            (Some(_), Some("tmp")) => {
                let _ = std::fs::remove_file(&path);
            },
            _ => {},
        }
    }
    images.sort_unstable();
    segments.sort_unstable();
    Ok((images, segments))
}

/// The newest archived image that is not past the target, judged by its position and, for a
/// moment in time, by the time its own commit carries. An image that sealed a fork holds the
/// state at the fork's cut, so for a position target it also stands for every position from
/// that cut up to its own. An image that cannot be read is skipped with a warning rather than
/// blocking every target behind it. Returns the image and the target to replay to: the
/// requested one, or the image's own position when the image stands in for the cut.
fn choose_base_image(
    archive: &Path,
    target: RecoveryTarget,
    images: &[u64],
    forks: &[ForkRecord],
    key: Option<&DataKey>,
) -> Result<(u64, RecoveryTarget)> {
    for &lsn in images.iter().rev() {
        let image = archive.join(format!("{lsn:020}.ckpt"));
        let seals_cut_at_or_before = |bound: u64| {
            forks
                .iter()
                .any(|fork| fork.sealed == lsn && fork.cut <= bound)
        };
        match read_checkpoint_image(&image, key) {
            Ok(contents) => {
                let (records, covered) = (contents.records, contents.covered_lsn);
                let time = image_commit_time(&records).unwrap_or(0);
                // A position between the fork's cut and the sealed image is the image itself:
                // the line holds nothing in between. Past the image, the request stands.
                if matches!(target, RecoveryTarget::Lsn(bound)
                    if bound < lsn && seals_cut_at_or_before(bound))
                {
                    return Ok((lsn, RecoveryTarget::Lsn(lsn)));
                }
                if !target.is_before(covered, time) {
                    return Ok((lsn, target));
                }
            },
            Err(e) => {
                tracing::warn!(image = %image.display(), error = %e, "skipping an unreadable archived image");
            },
        }
    }
    Err(Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "nusadb-btree: no archived image in {} is at or before the restore target",
            archive.display()
        ),
    )))
}

/// What [`assemble_log`] wrote.
struct AssembledChain {
    /// The chain is known to reach the target.
    reached: bool,
    /// The last position the chain holds.
    end: u64,
    /// The last position in the live log, read or not; `0` without one.
    live_last: u64,
}

/// Write the log to replay over the base image at `out`: every archived segment after the base,
/// in order, then the live log, each required to start no later than one past where the
/// previous one ended, and no further than the target needs.
fn assemble_log(
    archive: &Path,
    target: RecoveryTarget,
    out: &Path,
    base: u64,
    segments: &[u64],
    live_log: Option<&Path>,
    seal: Option<&nusadb_wal::RecordSeal>,
) -> Result<AssembledChain> {
    let refuse =
        |msg: String| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg));
    let corrupt = |source: &Path, hole: nusadb_wal::MidLogHole| {
        let after = if hole.forged {
            "with a record that fails authentication (altered, or sealed under another key)"
        } else if hole.next_valid_at.is_some() {
            "with records after it"
        } else {
            "with no valid record at all"
        };
        refuse(format!(
            "nusadb-btree: {} is corrupt at byte {} {after}; the restore cannot use it",
            source.display(),
            hole.at
        ))
    };
    let mut file = File::create(out).map_err(io_at("create", out))?;
    let mut end = base;
    let mut reached = false;
    let mut live_last = 0;
    let mut sources: Vec<std::path::PathBuf> = segments
        .iter()
        .filter(|&&l| l > base)
        .map(|l| archive.join(format!("{l:020}.log")))
        .collect();
    if let Some(live) = live_log {
        sources.push(live.to_path_buf());
    }
    for source in sources {
        // A position target is met once the history reaches it; a moment can only be known
        // met by reading on, so the chain must stay whole up to the record past it.
        if let RecoveryTarget::Lsn(bound) = target
            && end >= bound
        {
            break;
        }
        let bytes = std::fs::read(&source).map_err(io_at("read", &source))?;
        let is_live = live_log.is_some_and(|live| live == source);
        let Some(span) = log_span(&bytes, target, seal).map_err(|hole| corrupt(&source, hole))?
        else {
            continue; // an empty segment covers nothing
        };
        if is_live {
            live_last = span.last;
        }
        if span.first > end + 1 {
            return Err(refuse(format!(
                "nusadb-btree: the archive has a gap before {}: it starts at log position {} \
                 but the history ends at {end}; the segment in between is missing",
                source.display(),
                span.first
            )));
        }
        if span.opens_past_target {
            reached = true;
            break; // everything the target keeps is already in hand
        }
        // Only the valid prefix: a torn tail is what recovery would discard anyway, and kept
        // in the middle of the chain it would read as a hole.
        let good = usize::try_from(span.good_bytes).unwrap_or(bytes.len());
        std::io::Write::write_all(&mut file, bytes.get(..good).unwrap_or(&bytes))
            .map_err(io_at("write", out))?;
        end = end.max(span.last);
        if span.reaches_target {
            reached = true;
            break;
        }
    }
    file.sync_all().map_err(io_at("sync", out))?;
    if let RecoveryTarget::Lsn(bound) = target
        && end >= bound
    {
        reached = true;
    }
    // A live log the chain never needed still names positions the restored line must leave
    // behind, or a stale copy of it could one day chain onto the new line.
    if let Some(live) = live_log
        && live_last == 0
    {
        let bytes = std::fs::read(live).map_err(io_at("read", live))?;
        if let Some(span) = log_span(&bytes, target, seal).map_err(|hole| corrupt(live, hole))? {
            live_last = span.last;
        }
    }
    Ok(AssembledChain {
        reached,
        end,
        live_last,
    })
}

/// The marker a restore writes into the archive before moving files aside, naming what a crash
/// must finish: the cut, the sealed image that stands in for the moved files, and the
/// directory they move into.
struct PendingFork {
    cut: u64,
    sealed: u64,
    superseded: String,
}

impl PendingFork {
    const MARKER: &'static str = "fork.pending";

    fn marker(archive: &Path) -> std::path::PathBuf {
        archive.join(Self::MARKER)
    }

    /// Make the marker durable before any file moves.
    fn write(&self, archive: &Path) -> Result<()> {
        let marker = Self::marker(archive);
        let scratch = marker.with_extension("pending.tmp");
        let body = format!(
            "cut={}\nsealed={}\nsuperseded={}\n",
            self.cut, self.sealed, self.superseded
        );
        crate::crypt::write_fresh(&scratch, body.as_bytes())?;
        std::fs::rename(&scratch, &marker).map_err(io_from_to("rename", &scratch, &marker))?;
        sync_dir(archive)
    }

    /// Record the fork for good in the archive's `forks` file, once its sealed image is durable
    /// there: a record for an image that never arrived would vouch for whatever later took
    /// that name. A record already present is not repeated.
    fn record(&self, archive: &Path) -> Result<()> {
        if fork_records(archive)?
            .iter()
            .any(|fork| fork.sealed == self.sealed && fork.cut == self.cut)
        {
            return Ok(());
        }
        let path = archive.join(FORKS_FILE);
        // A crash mid-append can leave a torn last line; start the new record on its own line
        // rather than on the torn one.
        let torn = std::fs::read(&path)
            .is_ok_and(|bytes| !bytes.is_empty() && bytes.last() != Some(&b'\n'));
        let mut records = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(io_at("open", &path))?;
        let line = format!(
            "{}cut={} sealed={}\n",
            if torn { "\n" } else { "" },
            self.cut,
            self.sealed
        );
        std::io::Write::write_all(&mut records, line.as_bytes()).map_err(io_at("write", &path))?;
        records.sync_all().map_err(io_at("sync", &path))?;
        sync_dir(archive)
    }

    /// The marker left in `archive`, if any.
    fn read(archive: &Path) -> Result<Option<Self>> {
        let marker = Self::marker(archive);
        let text = match std::fs::read_to_string(&marker) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_at("read", &marker)(e)),
        };
        let field = |key: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
        };
        let parsed = (|| {
            Some(Self {
                cut: field("cut")?.parse().ok()?,
                sealed: field("sealed")?.parse().ok()?,
                superseded: field("superseded")?.to_owned(),
            })
        })();
        parsed.map(Some).ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "nusadb-btree: the fork marker {} is unreadable; remove it once the archive \
                     has been checked by hand",
                    Self::marker(archive).display()
                ),
            ))
        })
    }

    /// Move every image and segment past the cut, other than the sealed image, into the
    /// superseded directory, made durable. Files already moved are simply absent.
    fn complete(&self, archive: &Path) -> Result<()> {
        let (images, segments) = list_archive(archive)?;
        let superseded = archive.join(&self.superseded);
        let mut moved = false;
        for (lsn, ext) in images
            .iter()
            .map(|l| (*l, "ckpt"))
            .chain(segments.iter().map(|l| (*l, "log")))
        {
            if lsn > self.cut && lsn != self.sealed {
                std::fs::create_dir_all(&superseded)
                    .map_err(io_at("create the directory", &superseded))?;
                let name = format!("{lsn:020}.{ext}");
                let (from, to) = (archive.join(&name), superseded.join(&name));
                std::fs::rename(&from, &to).map_err(io_from_to("rename", &from, &to))?;
                // The image's segment list goes with it; its segments stay in the archive's
                // pages directory, which the lists of the images kept still refer to.
                let list = format!("{lsn:020}.segments");
                if ext == "ckpt" && archive.join(&list).exists() {
                    let (from, to) = (archive.join(&list), superseded.join(&list));
                    std::fs::rename(&from, &to).map_err(io_from_to("rename", &from, &to))?;
                }
                moved = true;
            }
        }
        if moved {
            sync_dir(&superseded)?;
            sync_dir(archive)?;
        }
        Ok(())
    }

    /// Remove the marker: the fork is done.
    fn clear(archive: &Path) -> Result<()> {
        let marker = Self::marker(archive);
        match std::fs::remove_file(&marker) {
            Ok(()) => sync_dir(archive),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_at("remove", &marker)(e)),
        }
    }
}

/// Refuse an archive that already names a position past everything a log has seen: it was
/// written by another line.
fn refuse_foreign_archive(dir: &Path, last_lsn: u64) -> Result<()> {
    let (images, segments) = list_archive(dir)?;
    let named = images
        .iter()
        .chain(segments.iter())
        .copied()
        .max()
        .unwrap_or(0);
    if named > last_lsn {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "nusadb-btree: the archive {} already holds history to log position {named}, \
                 past this database's {last_lsn}; it belongs to another line. Move it aside, or \
                 restore this database from it",
                dir.display()
            ),
        )));
    }
    Ok(())
}

/// The archive's record of every fork: one `cut=<n> sealed=<n>` line per restore, appended
/// before the fork's first move.
const FORKS_FILE: &str = "forks";

/// A fork recorded in the archive: the image at `sealed` holds the state as of `cut`.
struct ForkRecord {
    cut: u64,
    sealed: u64,
}

/// Every fork recorded in `archive`, oldest first; a line that does not parse is skipped. Two
/// records naming one sealed image with different cuts contradict each other and are refused.
fn fork_records(archive: &Path) -> Result<Vec<ForkRecord>> {
    let path = archive.join(FORKS_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_at("read", &path)(e)),
    };
    let records: Vec<ForkRecord> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let cut = fields.next()?.strip_prefix("cut=")?.parse().ok()?;
            let sealed = fields.next()?.strip_prefix("sealed=")?.parse().ok()?;
            Some(ForkRecord { cut, sealed })
        })
        .collect();
    if let Some(record) = records.iter().find(|a| {
        records
            .iter()
            .any(|b| b.sealed == a.sealed && b.cut != a.cut)
    }) {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "nusadb-btree: the fork records in {} name the image at {} with more than one \
                 cut; check the archive by hand before restoring from it",
                archive.join(FORKS_FILE).display(),
                record.sealed
            ),
        )));
    }
    Ok(records)
}

/// Finish or forget a fork an interrupted restore left in `archive`. With the sealed image
/// archived, the cut state exists and the moves are completed; without it nothing was moved
/// yet (the image is archived before the first move), so the marker is simply dropped and the
/// archive stands as it was.
fn settle_pending_fork(archive: &Path) -> Result<()> {
    let _ = std::fs::remove_file(PendingFork::marker(archive).with_extension("pending.tmp"));
    let Some(fork) = PendingFork::read(archive)? else {
        return Ok(());
    };
    if archive.join(format!("{:020}.ckpt", fork.sealed)).exists() {
        tracing::warn!(
            cut = fork.cut,
            superseded = %fork.superseded,
            "finishing a fork an interrupted restore left behind"
        );
        fork.record(archive)?;
        fork.complete(archive)?;
    } else {
        tracing::warn!(
            cut = fork.cut,
            "dropping a fork an interrupted restore never started"
        );
    }
    PendingFork::clear(archive)
}

/// A directory name under `archive` that no earlier fork used, for the files a restore cuts
/// away.
fn superseded_dir_name(archive: &Path) -> String {
    let stamp = unix_time_ms();
    let first = format!("superseded-{stamp}");
    if !archive.join(&first).exists() {
        return first;
    }
    (1..=u32::MAX)
        .map(|n| format!("superseded-{stamp}-{n}"))
        .find(|name| !archive.join(name).exists())
        .unwrap_or(first)
}

/// Where a restore builds the database before publishing it at `out_wal`.
fn restore_scratch_path(out_wal: &Path) -> std::path::PathBuf {
    let mut name = out_wal.as_os_str().to_owned();
    name.push(".restoring");
    std::path::PathBuf::from(name)
}

/// What a log segment's valid records cover, judged against a restore target.
struct LogSpan {
    /// The first record's position.
    first: u64,
    /// The last record's position.
    last: u64,
    /// The bytes up to the end of the last valid record.
    good_bytes: u64,
    /// The segment's first decisive record (any record for a position target, the first commit
    /// marker for a moment; commits sit in the log in commit order) already lies past the
    /// target, so nothing in the segment is kept.
    opens_past_target: bool,
    /// A record in the segment lies past the target, so no later segment is needed.
    reaches_target: bool,
}

/// The span of the valid records in a log file's bytes: `None` when it holds none, an error
/// when corruption sits in the middle of it (a torn tail is simply left out of the span).
fn log_span(
    bytes: &[u8],
    target: RecoveryTarget,
    seal: Option<&nusadb_wal::RecordSeal>,
) -> core::result::Result<Option<LogSpan>, nusadb_wal::MidLogHole> {
    let prefix = nusadb_wal::recover_sealed_prefix(bytes, seal)?;
    let Some(first) = prefix.records.first().map(|(lsn, _)| lsn.0) else {
        return Ok(None);
    };
    let decisive = prefix.records.iter().find(|(_, record)| {
        matches!(target, RecoveryTarget::Lsn(_)) || matches!(record, WalRecord::CommitTxn { .. })
    });
    Ok(Some(LogSpan {
        first,
        last: prefix.last_lsn,
        good_bytes: prefix.good_bytes,
        opens_past_target: decisive.is_some_and(|(lsn, record)| target.excludes(lsn.0, record)),
        reaches_target: prefix
            .records
            .iter()
            .any(|(lsn, record)| target.excludes(lsn.0, record)),
    }))
}

/// The wall clock as milliseconds since the Unix epoch, stamped on every commit marker so a log
/// can later be replayed up to a moment in time. A clock set before 1970 reads as `0`, the same
/// value a record written before commits carried a time decodes to.
fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Append the commit marker for `txn`, honoring the DST WAL-append fault point. In production
/// (no `dst-fault`) this is a plain `writer.append`; under `dst-fault`, an armed one-shot fault
/// makes it report ENOSPC (`StorageFull`) *before* writing anything, so a test can drive the
/// disk-full commit/abort path without a real full disk. Kept a free function so it never carries
/// an unused `self` when the fault point is compiled out.
fn append_commit_marker(
    engine: &BtreeEngine,
    writer: &mut WalWriter<File>,
    txn: TxnId,
) -> Result<nusadb_core::Lsn> {
    #[cfg(feature = "dst-fault")]
    if engine
        .dst_fail_next_wal_append
        .swap(false, Ordering::SeqCst)
    {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "dst-fault: injected ENOSPC on WAL append",
        )));
    }
    #[cfg(not(feature = "dst-fault"))]
    let _ = engine; // the fault point is compiled out in production builds
    writer.append(&WalRecord::CommitTxn {
        txn,
        unix_ms: unix_time_ms(),
    })
}

impl TxnDomain {
    /// A view taken NOW for `own`: other active transactions invisible, later ids invisible.
    fn fresh_view(&self, own: u64) -> ReadView {
        let mut active = self.active.clone();
        active.remove(&own);
        ReadView {
            own,
            active,
            horizon: self.next_txn_id,
        }
    }

    /// The view `txn` reads under — its `pinned` **statement snapshot**.
    ///
    /// Every level reads under one snapshot, so all reads WITHIN a single statement observe a
    /// consistent view: previously `READ COMMITTED`/`READ UNCOMMITTED`
    /// took a *fresh* view on every engine call, so a statement touching two tables (a join, a
    /// self-join, two scalar subqueries) could read each under a different snapshot and, with a
    /// concurrent transfer committing between the two reads, see money created from nothing. The
    /// snapshot is fixed at `BEGIN` for `REPEATABLE READ`/`SERIALIZABLE`; for `READ COMMITTED`/`READ
    /// UNCOMMITTED` it is refreshed at each statement start ([`BtreeEngine::begin_statement`]), so a
    /// later statement still sees transactions that committed in between (standard RC).
    fn view_for(&self, txn: u64) -> Result<ReadView> {
        let state = self.txns.get(&txn).ok_or_else(|| unknown_txn(TxnId(txn)))?;
        Ok(state.pinned.clone())
    }

    /// No-wait write admission for `txn` against a row whose newest version is `meta`:
    ///
    /// - newest version written by a concurrent (active) other transaction → conflict (40001);
    /// - **first-updater-wins (all isolation levels):** a newest version whose creator this
    ///   transaction's `BEGIN` snapshot cannot see was committed *after* this transaction began,
    ///   so writing over it would lose the concurrent update — conflict (40001), not last-writer-
    ///   wins. This is the lost-update guard the OCC engine relies on:
    ///   under `READ COMMITTED` a statement re-reads the latest committed value, but the value it
    ///   *wrote back* was computed from a read that may predate a now-committed concurrent write,
    ///   so the write itself must abort-and-retry (the no-wait OCC discipline) — the
    ///   caller retries and recomputes against the committed value. Reads stay fresh per level
    ///   (see [`State::view_for`]); only write admission consults the begin snapshot.
    /// - newest version already deleted: by an active other → conflict; by a transaction the begin
    ///   snapshot cannot see → conflict (first-updater-wins on the delete); otherwise (a delete
    ///   already visible at `BEGIN`, or this transaction's own) the row is gone → not-found.
    fn admit_write(&self, txn: u64, meta: RowMeta, tid: Tid) -> Result<()> {
        let other_active = |id: u64| id != txn && self.active.contains(&id);
        // The begin snapshot: a version whose creator it cannot see was committed after this
        // transaction began. Absent only for an unknown txn (rejected earlier), so default to a
        // conflict-free view.
        let unseen = |stamp: u64| {
            self.txns
                .get(&txn)
                .is_some_and(|state| !state.pinned.sees(stamp))
        };
        if other_active(meta.xmin) {
            return Err(Error::SerializationConflict { txn: TxnId(txn) });
        }
        if meta.xmax != mvcc::NO_XMAX {
            if other_active(meta.xmax) || unseen(meta.xmax) {
                return Err(Error::SerializationConflict { txn: TxnId(txn) });
            }
            return Err(tuple_not_found(tid));
        }
        if unseen(meta.xmin) {
            return Err(Error::SerializationConflict { txn: TxnId(txn) });
        }
        Ok(())
    }

    /// Acquire `id` for `txn` in the requested mode, no-wait: a conflict is an immediate
    /// [`Error::SerializationConflict`] (the caller retries), never a block — so no deadlock can
    /// form. Re-entrant (a lock already held at or above the requested strength is a no-op); a
    /// shared → exclusive upgrade succeeds only for a sole holder.
    fn acquire_lock(&mut self, txn: u64, id: LockId, exclusive: bool) -> Result<()> {
        // Every caller guards the transaction's existence, but a lock granted to an unknown
        // transaction could never be released — refuse defensively rather than leak.
        if !self.txns.contains_key(&txn) {
            return Err(unknown_txn(TxnId(txn)));
        }
        let entry = self.locks.entry(id).or_default();
        if let Some(&held_exclusive) = entry.holders.get(&txn) {
            if held_exclusive || !exclusive {
                return Ok(());
            }
            if entry.holders.len() == 1 {
                entry.holders.insert(txn, true);
                return Ok(());
            }
            return Err(Error::SerializationConflict { txn: TxnId(txn) });
        }
        let compatible = if exclusive {
            entry.holders.is_empty()
        } else {
            entry.holders.values().all(|&e| !e)
        };
        if !compatible {
            return Err(Error::SerializationConflict { txn: TxnId(txn) });
        }
        entry.holders.insert(txn, exclusive);
        if let Some(t) = self.txns.get_mut(&txn) {
            t.locks.push(id);
        }
        Ok(())
    }

    /// Release every lock in `held` for `txn` — called once when the transaction ends.
    fn release_locks(&mut self, txn: u64, held: &[LockId]) {
        for id in held {
            if let Some(entry) = self.locks.get_mut(id) {
                entry.holders.remove(&txn);
                if entry.holders.is_empty() {
                    self.locks.remove(id);
                }
            }
        }
    }

    /// The exclusive table lock a DDL change that drops, rewrites or re-indexes `table` takes
    /// before touching it, held until `txn` ends: it waits for no one (no-wait, like every lock),
    /// so a concurrent writer's shared intention refuses it with `40001`. A prepared transaction's
    /// intention refuses it with [`Error::ObjectInUse`] (`55006`) instead, since retrying cannot help
    /// until someone finishes that transaction, and changing the table under it would leave its
    /// prepare records pointing at a table or index that is gone or reshaped.
    fn lock_table_for_ddl(&mut self, txn: u64, table: u64, label: &str) -> Result<()> {
        let id = LockId::Table { table };
        match self.acquire_lock(txn, id, true) {
            Ok(()) => Ok(()),
            Err(conflict) => {
                let prepared = self.locks.get(&id).and_then(|h| {
                    h.holders.keys().find_map(|holder| {
                        self.txns
                            .get(holder)
                            .and_then(|s| s.prepared.as_ref())
                            .map(|_| *holder)
                    })
                });
                let gid = prepared.and_then(|holder| {
                    self.prepared_gids
                        .iter()
                        .find(|(_, t)| **t == holder)
                        .map(|(gid, _)| gid.clone())
                });
                Err(gid.map_or(conflict, |gid| {
                    Error::ObjectInUse(format!(
                        "table \"{label}\" is in use by prepared transaction \"{gid}\"; finish it \
                         with COMMIT PREPARED or ROLLBACK PREPARED first"
                    ))
                }))
            },
        }
    }

    /// The shared table-intention lock every row write and row/key lock takes first, so a
    /// concurrent `LOCK TABLE ACCESS EXCLUSIVE` genuinely excludes all table activity
    /// (multi-granularity the lock-table contract carried over from the predecessor engine).
    fn lock_table_intention(&mut self, txn: u64, table: u64) -> Result<()> {
        self.acquire_lock(txn, LockId::Table { table }, false)
    }
}

/// The streaming scans open right now, keyed by a registration number: each one's view (pinned
/// against purge) and a handle on its state, so a writer can drain the scans its own transaction
/// has open on a table before it changes that table.
#[derive(Debug, Default)]
struct ScanViews {
    next: u64,
    views: HashMap<u64, OpenScan>,
}

/// One open streaming scan as the registry sees it.
#[derive(Debug)]
struct OpenScan {
    /// The view purge treats as pinned: the scan's view with its own transaction counted as not
    /// yet seen, so nothing that transaction later drops or rewrites is freed under the scan.
    pin: ReadView,
    txn: u64,
    table: u64,
    /// An index range scan, which (unlike a table scan) can reach rows its own transaction
    /// inserts after it opened, so it is also drained before that transaction inserts.
    index: bool,
    state: std::sync::Weak<Mutex<StreamState>>,
}

impl ScanViews {
    /// Register an open scan; the returned key unregisters it.
    fn register(views: &Mutex<Self>, scan: OpenScan) -> Result<u64> {
        let mut guard = views.lock().map_err(|_| poisoned())?;
        let key = guard.next;
        guard.next = guard.next.wrapping_add(1);
        guard.views.insert(key, scan);
        drop(guard);
        Ok(key)
    }

    /// The views purge must treat as pinned.
    fn pins(&self) -> impl Iterator<Item = ReadView> + '_ {
        self.views.values().map(|scan| scan.pin.clone())
    }
}

/// Rows a streaming scan keeps per batch, the tuple bytes after which a batch ends early, and the
/// entries it may visit in one batch (visible or not) before it yields the reclamation gate.
const STREAM_BATCH_ROWS: usize = 1024;
const STREAM_BATCH_BYTES: usize = 1 << 20;
const STREAM_BATCH_VISITS: usize = 8192;

/// A table scan that reads the tree a batch at a time. Each batch walks the leaves from the row id
/// after the last one visited, under the reclamation gate for that batch only, and keeps the rows
/// visible under the scan's read view. The view stays registered with purge for the scan's life,
/// so nothing a later batch may reach is freed in between, and a B-link walk from a row id finds
/// every row at or past it however the tree split meanwhile. It reads exactly what a scan read
/// whole at open would: rows inserted later have row ids at or past `end` and are never reached,
/// and before its own transaction updates or deletes a row of the table, the scan is drained into
/// its buffer (see [`BtreeEngine::drain_open_scans`]).
struct StreamScan {
    state: Arc<Mutex<StreamState>>,
    views: Arc<Mutex<ScanViews>>,
    key: u64,
}

/// A streaming scan's position and buffered rows.
struct StreamState {
    store: Arc<PagedStore>,
    reclaim: Arc<ReclaimGate>,
    view: ReadView,
    root: nusadb_core::PageId,
    /// The first row id the scan does not read: the table's next row id when it opened.
    end: u64,
    /// The first row id the next batch reads from.
    cursor: u64,
    done: bool,
    /// A drain failed part way: what is buffered may be incomplete, so every later read fails.
    broken: bool,
    buffered: std::collections::VecDeque<(Tid, SharedTuple)>,
    /// For an index range scan: the index walked in place of the table's row-id order.
    index: Option<IndexRange>,
}

/// An index range a streaming scan walks a batch at a time, in `(key, row)` order.
struct IndexRange {
    data: Arc<RwLock<IndexData>>,
    lo: Bound<Vec<u8>>,
    hi: Bound<Vec<u8>>,
    /// The last entry the previous batch visited; the next batch starts just past it.
    resume: Option<(Vec<u8>, u64)>,
}

impl std::fmt::Debug for StreamState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamState")
            .field("cursor", &self.cursor)
            .field("end", &self.end)
            .field("done", &self.done)
            .field("buffered", &self.buffered.len())
            .finish_non_exhaustive()
    }
}

impl StreamState {
    /// Read the next batch of visible rows into the buffer.
    fn fill(&mut self) -> Result<()> {
        if self.index.is_some() {
            return self.fill_from_index();
        }
        let undo = self.reclaim.read()?;
        let tree = ClusteredTree::open(&*self.store, self.root);
        let mut scratch = Vec::new();
        let mut last = None;
        let mut bytes = 0_usize;
        let mut visits = 0_usize;
        let mut full = false;
        let mut past_end = false;
        let end = self.end;
        let buffered = &mut self.buffered;
        let view = &self.view;
        tree.scan_from_stored_with(self.cursor, |row_id, stored, overflow| {
            if row_id >= end {
                past_end = true;
                return Ok(false);
            }
            last = Some(row_id);
            visits += 1;
            let (meta, _) = mvcc::decode_row(stored).ok_or_else(|| corrupt_row(row_id))?;
            if let Some(visible) = match mvcc::visible_version(meta, &undo.arena, view) {
                Some(mvcc::Visible::Head) => {
                    Some(head_tuple(&tree, row_id, stored, overflow, &mut scratch)?)
                },
                Some(mvcc::Visible::Arena(tuple)) => Some(tuple),
                None => None,
            } {
                bytes = bytes.saturating_add(visible.len());
                buffered.push_back((tid_of(row_id), SharedTuple::from(visible)));
            }
            full = buffered.len() >= STREAM_BATCH_ROWS
                || bytes >= STREAM_BATCH_BYTES
                || visits >= STREAM_BATCH_VISITS;
            Ok(!full)
        })?;
        match last {
            Some(row_id) if full && !past_end && row_id < u64::MAX => self.cursor = row_id + 1,
            _ => self.done = true,
        }
        Ok(())
    }

    /// Read the next batch of an index range scan: the entries after the last one visited, each
    /// resolved to its row through the same two visibility hops as a whole-range index scan (the
    /// entry's own stamps, then the base row under the scan's view).
    fn fill_from_index(&mut self) -> Result<()> {
        let Some(range) = self.index.as_mut() else {
            self.done = true;
            return Ok(());
        };
        let data = Arc::clone(&range.data);
        let data = data.read().map_err(|_| poisoned())?;
        let undo = self.reclaim.read()?;
        let tree = ClusteredTree::open(&*self.store, self.root);
        let resume = range.resume.take();
        let view = &self.view;
        let buffered = &mut self.buffered;
        let mut next_resume = None;
        let mut bytes = 0_usize;
        let mut visits = 0_usize;
        let mut visit = |key: &[u8], row: u64, metas: &[EntryMeta]| -> Result<bool> {
            visits += 1;
            if IndexData::entry_visible(metas, view)
                && let Some((stored, overflow)) = tree.get_stored(row)?
            {
                let (meta, _) = mvcc::decode_row(&stored).ok_or_else(|| corrupt_row(row))?;
                let mut scratch = Vec::new();
                let visible = match mvcc::visible_version(meta, &undo.arena, view) {
                    Some(mvcc::Visible::Head) => {
                        Some(head_tuple(&tree, row, &stored, overflow, &mut scratch)?)
                    },
                    Some(mvcc::Visible::Arena(tuple)) => Some(tuple),
                    None => None,
                };
                if let Some(visible) = visible {
                    bytes = bytes.saturating_add(visible.len());
                    buffered.push_back((tid_of(row), SharedTuple::from(visible)));
                }
            }
            let full = buffered.len() >= STREAM_BATCH_ROWS
                || bytes >= STREAM_BATCH_BYTES
                || visits >= STREAM_BATCH_VISITS;
            if full {
                next_resume = Some((key.to_vec(), row));
            }
            Ok(!full)
        };
        // A later batch enters the index just past the last entry the previous one visited.
        match &resume {
            Some((key, row)) => data.scan_after(
                &self.store,
                (key.as_slice(), *row),
                as_slice_bound(&range.hi),
                &mut visit,
            )?,
            None => data.scan(
                &self.store,
                as_slice_bound(&range.lo),
                as_slice_bound(&range.hi),
                false,
                &mut visit,
            )?,
        }
        drop(undo);
        drop(data);
        match next_resume {
            Some(position) => range.resume = Some(position),
            None => self.done = true,
        }
        Ok(())
    }

    /// Read the next batch; a failure closes the scan, since the batch may be half buffered.
    fn fill_or_break(&mut self) -> Result<()> {
        let filled = self.fill();
        if filled.is_err() {
            self.broken = true;
            self.done = true;
            self.buffered.clear();
        }
        filled
    }

    /// Read every remaining row into the buffer.
    fn drain(&mut self) -> Result<()> {
        while !self.done {
            self.fill_or_break()?;
        }
        Ok(())
    }
}

impl TupleScan for StreamScan {
    fn try_next(&mut self) -> Result<Option<(Tid, SharedTuple)>> {
        let mut state = self.state.lock().map_err(|_| poisoned())?;
        if state.broken {
            return Err(Error::Io(std::io::Error::other(
                "the scan could not be read ahead of its transaction's write and is closed",
            )));
        }
        while state.buffered.is_empty() && !state.done {
            state.fill_or_break()?;
        }
        Ok(state.buffered.pop_front())
    }
}

impl Drop for StreamScan {
    fn drop(&mut self) {
        if let Ok(mut views) = self.views.lock() {
            views.views.remove(&self.key);
        }
    }
}

/// The scan the treaty hands back for a SERIALIZABLE transaction: the rows visible under the
/// caller's read view, materialized at open in row-id order (a stable snapshot for the scan's
/// lifetime).
struct VecScan {
    rows: std::vec::IntoIter<(Tid, SharedTuple)>,
}

impl TupleScan for VecScan {
    fn try_next(&mut self) -> Result<Option<(Tid, SharedTuple)>> {
        Ok(self.rows.next())
    }
}

#[allow(
    clippy::significant_drop_tightening,
    reason = "each sharded guard IS the critical section of its domain: dropping it earlier \
              than its last use would race the very invariant it guards (see the latching \
              discipline on the struct docs)"
)]
impl nusadb_core::StorageEngine for BtreeEngine {
    fn begin_statement(&self, txn: TxnId) -> Result<()> {
        self.ensure_healthy()?;
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        if let Some(state) = t.txns.get_mut(&txn.0) {
            state.statements += 1;
        }
        // Refresh the statement snapshot for READ COMMITTED / READ UNCOMMITTED so this statement's
        // reads see a fresh, consistent view. REPEATABLE READ / SERIALIZABLE
        // keep the BEGIN-pinned snapshot. An unknown/ended txn is tolerated (a no-op), matching the
        // engine's other txn-id-lenient calls — a spurious refresh cannot break correctness.
        let refresh = matches!(
            t.txns.get(&txn.0).map(|s| s.level),
            Some(IsolationLevel::ReadCommitted | IsolationLevel::ReadUncommitted)
        );
        if refresh {
            let view = t.fresh_view(txn.0);
            if let Some(state) = t.txns.get_mut(&txn.0) {
                state.pinned = view;
            }
        }
        Ok(())
    }

    fn admission_paused(&self) -> bool {
        self.admission_paused_flag.load(Ordering::Acquire)
    }

    fn begin_fresh_reads(&self, txn: TxnId) -> Result<()> {
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        let view = t.fresh_view(txn.0);
        let state = t.txns.get_mut(&txn.0).ok_or_else(|| unknown_txn(txn))?;
        let previous = std::mem::replace(&mut state.pinned, view);
        state.fresh_reads = Some(match state.fresh_reads.take() {
            Some((depth, saved)) => (depth + 1, saved),
            None => (1, previous),
        });
        Ok(())
    }

    fn end_fresh_reads(&self, txn: TxnId) -> Result<()> {
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        let Some(state) = t.txns.get_mut(&txn.0) else {
            return Ok(());
        };
        state.fresh_reads = match state.fresh_reads.take() {
            Some((1, saved)) => {
                // A `READ COMMITTED` transaction's next statement refreshes its snapshot anyway;
                // a `REPEATABLE READ` / `SERIALIZABLE` one goes back to the one it began with.
                state.pinned = saved;
                None
            },
            Some((depth, saved)) => Some((depth - 1, saved)),
            None => None,
        };
        Ok(())
    }

    fn begin(&self, level: IsolationLevel) -> Result<TxnId> {
        self.ensure_healthy()?;
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        // A checkpoint draining the active set holds new transactions here, never for longer than
        // its bounded pause plus the checkpoint itself; the wait releases the lock, so the
        // transactions already running end normally and wake it.
        while t.admission_paused > 0 {
            t = self.txn_ended.wait(t).map_err(|_| poisoned())?;
        }
        let id = t.next_txn_id;
        t.next_txn_id += 1;
        t.active.insert(id);
        // Snapshot the FINISHED-instant versions (only when the check will consult them —
        // never clone on the non-SERIALIZABLE fast path).
        let write_versions = if matches!(level, IsolationLevel::Serializable) {
            t.table_write_versions_finished.clone()
        } else {
            HashMap::new()
        };
        let pinned = t.fresh_view(id);
        t.txns.insert(
            id,
            TxnState {
                undo: UndoLog::default(),
                savepoints: Vec::new(),
                level,
                pinned,
                reads: IdSet::default(),
                predicate_reads: HashSet::new(),
                index_reads: HashMap::new(),
                created_tables: IdSet::default(),
                dropped_tables: IdMap::default(),
                locks: Vec::new(),
                // The FINISHED-instant versions at begin (SSI narrowing) — empty for
                // levels that never validate reads.
                write_versions_at_begin: write_versions,
                write_bytes: 0,
                prepared: None,
                fresh_reads: None,
                statements: 0,
            },
        );
        Ok(TxnId(id))
    }

    fn txn_isolation(&self, txn: TxnId) -> Option<IsolationLevel> {
        let t = self.txns.lock().ok()?;
        t.txns.get(&txn.0).map(|t| t.level)
    }

    fn data_version(&self) -> Option<u64> {
        Some(self.data_version.load(Ordering::SeqCst))
    }

    fn commit(&self, txn: TxnId) -> Result<()> {
        self.ensure_healthy()?;
        self.finish_open_scans(txn);
        // The commit gate makes [SSI check → marker append → staged insert] one atomic step
        // across committers: the check must observe every earlier committer as staged or
        // committed, or two symmetric write-skew transactions could each pass their check
        // before either stages.
        let gate = self.commit_gate.lock().map_err(|_| poisoned())?;
        {
            let t = self.txns.lock().map_err(|_| poisoned())?;
            match t.txns.get(&txn.0) {
                None => return Err(unknown_txn(txn)),
                Some(state) if state.prepared.is_some() => return Err(prepared::is_prepared(txn)),
                Some(_) => {},
            }
        }
        let gate = self.refuse_standby_write(txn, gate)?;
        // SERIALIZABLE read-write antidependency check: if a row
        // this transaction read was modified by a concurrent transaction that has since committed,
        // the schedule is not serializable — abort it (the caller retries), undoing its writes
        // exactly like a rollback. Done BEFORE the durability point so an aborted transaction
        // leaves no commit marker.
        let conflict = match self.serializable_read_conflict(txn.0) {
            Ok(conflict) => conflict,
            Err(e) => {
                // Defense in depth: the SSI check itself failed
                // (e.g. a page-store I/O error). The transaction is intact and un-staged, so roll
                // it back ourselves before surfacing the error — a forgotten caller rollback must
                // not strand it in `active` with its locks held.
                let state = self.take_txn(txn)?;
                drop(gate);
                self.abort(txn, state);
                return Err(e);
            },
        };
        if conflict {
            // Abort exactly like ROLLBACK (same neutralization of non-transactional side effects),
            // then surface the conflict — consistent with SSI's abort-at-commit discipline.
            // The transaction stays in `active` until the undo completes (see `abort`).
            let state = self.take_txn(txn)?;
            drop(gate);
            self.abort(txn, state);
            return Err(Error::SerializationConflict { txn });
        }
        // Durability point (group commit): STAGE the commit under the gate — append the
        // marker (fixing this commit's log order) while the transaction stays in `active`, so no
        // view sees its writes yet — then run the fsync OUTSIDE every latch through the group
        // coordinator, where one fsync serves every commit staged while it was in flight. If the
        // fsync fails, the transaction stays active (the caller may retry or roll back; on
        // replay a later abort marker overrides the possibly-flushed commit marker).
        let seq = match &self.wal {
            // In-memory engine: no durability point; the transaction ends right here (under the
            // gate, so a SERIALIZABLE checker never observes a marker-less in-between).
            None => {
                let deltas = {
                    let mut t = self.txns.lock().map_err(|_| poisoned())?;
                    // In-memory, stage and finish coincide: bump both instants under one lock hold.
                    t.bump_staged_versions(txn.0);
                    t.bump_finished_versions(txn.0);
                    Self::finish_commit(&mut t, txn, &self.data_version, &self.txn_ended)
                };
                // Fold the net row change into the approximate counters with `txns` released.
                self.apply_commit_deltas(&deltas)?;
                return Ok(());
            },
            Some(wal) => {
                // Read-only fast path: a transaction that wrote nothing has
                // no txn-scoped WAL records — no marker to order, nothing to replay — so its
                // commit needs no durability point. Every wire round-trip runs in an implicit
                // transaction, so a plain SELECT otherwise paid a full group-commit fsync
                // (measured ~5ms/query floor on Linux loopback, ~100x the reference round-
                // trip). `undo` captures every txn-scoped write (rollback correctness already
                // depends on that): rows, DDL, index/constraint ops, ANALYZE — while
                // `nextval` is non-transactional and already durable at op time
                // (`log_durable`), so skipping its enclosing commit marker loses nothing.
                {
                    let mut t = self.txns.lock().map_err(|_| poisoned())?;
                    if t.txns.get(&txn.0).is_some_and(|s| s.undo.is_empty()) {
                        // A write-free commit changes no row count — the delta map is empty.
                        let _ =
                            Self::finish_commit(&mut t, txn, &self.data_version, &self.txn_ended);
                        return Ok(());
                    }
                }
                let lsn = {
                    let mut wal = wal.lock().map_err(|_| poisoned())?;
                    // The commit-marker append honors the DST ENOSPC fault point
                    // (`append_commit_marker`); a disk-full failure drives the abort path below.
                    match append_commit_marker(self, &mut wal.writer, txn) {
                        Ok(lsn) => lsn,
                        Err(e) => {
                            drop(wal);
                            // Defense in depth: the commit marker
                            // could not be appended (e.g. ENOSPC). Nothing is staged yet and the
                            // transaction is intact, so roll it back ourselves before surfacing the
                            // error — never leave it stranded in `active` with its locks held.
                            let state = self.take_txn(txn)?;
                            drop(gate);
                            self.abort(txn, state);
                            return Err(e);
                        },
                    }
                };
                let mut t = self.txns.lock().map_err(|_| poisoned())?;
                t.bump_staged_versions(txn.0);
                t.staged.insert(txn.0);
                lsn.0
            },
        };
        drop(gate);
        let flushed = self.group.commit(seq, || {
            let Some(wal) = &self.wal else {
                // Unreachable: `seq` only exists on the durable path.
                return Err(std::io::Error::other("group commit without a WAL"));
            };
            self.flush_and_sync(wal)
        });
        let Ok(mut t) = self.txns.lock() else {
            // The commit is already durable (the fsync above succeeded), so returning an error would
            // lie — the transaction WILL resurrect as committed on restart
            // A poisoned lock means a prior panic left engine state
            // undefined; the only sound response is to stop, letting recovery replay the durable
            // commit honestly. `process::abort`, not `panic!` (a panic in the server's
            // `spawn_blocking` task is caught by the runtime and would keep serving).
            eprintln!(
                "nusadb-btree: FATAL: txns lock poisoned after a durable commit; aborting so \
                 recovery replays the committed transaction on restart"
            );
            std::process::abort();
        };
        t.staged.remove(&txn.0);
        if let Err(e) = flushed {
            // A WAL commit durability failure (write or fsync) is UNRECOVERABLE and MUST stop the
            // process. A failed `fsync` may have left the `CommitTxn`
            // record in the OS page cache while the kernel marked the page clean (the 2018
            // "fsyncgate" hazard) — so the transaction could still reach disk and RESURRECT as
            // committed after a restart, even though returning an error here would report failure
            // to the client. Retrying the fsync is unsound (a second fsync may report success while
            // the data is already lost), and the antidote `AbortTxn` marker is likewise not
            // durably guaranteed. So, taking the standard post-fsyncgate durability stance, do NOT
            // return and keep serving possibly-lost / possibly-resurrecting data — abort the
            // process so recovery replays the durable prefix honestly on restart. `process::abort`
            // (not
            // `panic!`) is deliberate: a panic inside the server's `spawn_blocking` task is caught
            // by the runtime and the process would keep serving.
            drop(t);
            eprintln!(
                "nusadb-btree: FATAL: WAL commit fsync failed ({e}); aborting to preserve \
                 durability (an fsync failure is unrecoverable; the database recovers its durable \
                 prefix on restart)"
            );
            std::process::abort();
        }
        // The writes become visible to new readers here — bump the FINISHED instant while the
        // state (and its undo) is still present.
        t.bump_finished_versions(txn.0);
        let deltas = Self::finish_commit(&mut t, txn, &self.data_version, &self.txn_ended);
        drop(t); // release `txns` before the approximate-counter update takes the catalog guard
        self.apply_commit_deltas(&deltas)?;
        Ok(())
    }

    fn rollback(&self, txn: TxnId) -> Result<()> {
        self.finish_open_scans(txn);
        let state = {
            let mut t = self.txns.lock().map_err(|_| poisoned())?;
            // A prepared transaction is finished only by name, from whichever session.
            if t.txns.get(&txn.0).is_some_and(|s| s.prepared.is_some()) {
                return Err(prepared::is_prepared(txn));
            }
            t.txns.remove(&txn.0).ok_or_else(|| unknown_txn(txn))?
            // Still in `active`: the transaction leaves it only after the undo completes (see
            // `abort` — a ReadView equates "ended and present" with committed).
        };
        self.abort(txn, state);
        Ok(())
    }

    fn savepoint(&self, txn: TxnId, name: &str) -> Result<()> {
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        let txn_state = t.txns.get_mut(&txn.0).ok_or_else(|| unknown_txn(txn))?;
        let (undo, locks) = (txn_state.undo.len(), txn_state.locks.len());
        // A savepoint of a name already in use stacks on the older one, as in the reference:
        // RELEASE and ROLLBACK TO find the newest, and the older one is still there after it.
        txn_state.savepoints.push(Savepoint {
            name: name.to_owned(),
            undo,
            locks,
        });
        Ok(())
    }

    fn rollback_to(&self, txn: TxnId, name: &str) -> Result<()> {
        self.ensure_healthy()?;
        self.drain_open_scans(txn, None)?;
        let (tail, lock_mark) = {
            let mut t = self.txns.lock().map_err(|_| poisoned())?;
            let txn_state = t.txns.get_mut(&txn.0).ok_or_else(|| unknown_txn(txn))?;
            let Some(pos) = txn_state.savepoints.iter().rposition(|sp| sp.name == name) else {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("savepoint {name} does not exist"),
                )));
            };
            let (mark, lock_mark) = txn_state
                .savepoints
                .get(pos)
                .map_or((0, 0), |sp| (sp.undo, sp.locks));
            // Keep the savepoint itself (SQL: ROLLBACK TO leaves it re-usable); drop later ones.
            txn_state.savepoints.truncate(pos + 1);
            // A drop undone here puts its table back, so it is no longer this transaction's.
            txn_state.dropped_tables.retain(|_, at| *at < mark);
            (txn_state.undo.split_off(mark), lock_mark)
        };
        // Compensations are appended and the memory undo applied under one catalog guard, so
        // replay's view of catalog-shaped inverses can never interleave with a concurrent DDL.
        // A standby logged nothing for these ops (every write of its own is refused at its log
        // step), so there is nothing to compensate and nothing it may append.
        self.rollback_tail(txn, tail, !self.is_standby())?;
        // The locks first taken since the savepoint go with the work they guarded, now undone, as
        // the reference does. A lock held before it stays, in the mode it has now.
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        let taken = match t.txns.get_mut(&txn.0) {
            Some(state) if state.locks.len() > lock_mark => state.locks.split_off(lock_mark),
            _ => Vec::new(),
        };
        t.release_locks(txn.0, &taken);
        Ok(())
    }

    fn release_savepoint(&self, txn: TxnId, name: &str) -> Result<()> {
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        let txn_state = t.txns.get_mut(&txn.0).ok_or_else(|| unknown_txn(txn))?;
        let Some(pos) = txn_state.savepoints.iter().rposition(|sp| sp.name == name) else {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("savepoint {name} does not exist"),
            )));
        };
        // Forget the marker and everything after it; all writes stay (RELEASE, not ROLLBACK TO),
        // so a later ROLLBACK TO this name fails.
        txn_state.savepoints.truncate(pos);
        Ok(())
    }

    fn prepare_transaction(
        &self,
        txn: TxnId,
        gid: &str,
        owner: &str,
        database: &str,
    ) -> Result<()> {
        self.prepare_txn(txn, gid, owner, database)
    }

    fn commit_prepared(&self, gid: &str, owner: Option<&str>) -> Result<()> {
        self.finish_prepared(gid, owner, true)
    }

    fn rollback_prepared(&self, gid: &str, owner: Option<&str>) -> Result<()> {
        self.finish_prepared(gid, owner, false)
    }

    fn list_prepared(&self) -> Result<Vec<nusadb_core::PreparedTransaction>> {
        self.prepared_list()
    }

    fn lock_row(&self, txn: TxnId, table: TableId, tid: Tid, mode: RowLockMode) -> Result<()> {
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        if !t.txns.contains_key(&txn.0) {
            return Err(unknown_txn(txn));
        }
        // The shared table intention first, so a concurrent `LOCK TABLE ACCESS EXCLUSIVE`
        // conflicts with this row lock — then the row lock itself. No-wait: a conflict is a
        // `SerializationConflict`, not a block (the no-wait discipline).
        t.lock_table_intention(txn.0, table.0)?;
        t.acquire_lock(
            txn.0,
            LockId::Row {
                table: table.0,
                page: tid.page.0,
                slot: tid.slot.0,
            },
            matches!(mode, RowLockMode::Exclusive),
        )
    }

    fn lock_row_current(
        &self,
        txn: TxnId,
        table: TableId,
        tid: Tid,
        mode: RowLockMode,
    ) -> Result<LockedRow> {
        // With the row lock held no other transaction can write the row (a writer takes the same
        // lock), so its newest version is settled: whoever wrote it has committed, or it is this
        // transaction's own. A version the snapshot cannot see was committed after the snapshot
        // was taken, while the row lock was free; the caller read an older version.
        let snapshot = {
            let mut t = self.txns.lock().map_err(|_| poisoned())?;
            if !t.txns.contains_key(&txn.0) {
                return Err(unknown_txn(txn));
            }
            t.lock_table_intention(txn.0, table.0)?;
            t.acquire_lock(
                txn.0,
                LockId::Row {
                    table: table.0,
                    page: tid.page.0,
                    slot: tid.slot.0,
                },
                matches!(mode, RowLockMode::Exclusive),
            )?;
            t.view_for(txn.0)?
        };
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let t = cat
            .tables
            .get(&table.0)
            .ok_or_else(|| self.missing_table(&cat, txn, table))?;
        let row_id = row_id_of(tid);
        let tree = ClusteredTree::open(&*self.store, t.root_id());
        let Some((stored, overflow)) = tree.get_stored(row_id)? else {
            // Purged: deleted long enough ago that no transaction needs it.
            return Ok(LockedRow::Deleted);
        };
        let (meta, _) = mvcc::decode_row(&stored).ok_or_else(|| corrupt_row(row_id))?;
        if meta.xmax != mvcc::NO_XMAX {
            // A delete the snapshot sees would have kept the row out of the caller's read, so this
            // one came after it.
            return Ok(LockedRow::Deleted);
        }
        if snapshot.sees(meta.xmin) {
            return Ok(LockedRow::Unchanged);
        }
        let mut scratch = Vec::new();
        let tuple = head_tuple(&tree, row_id, &stored, overflow, &mut scratch)?;
        Ok(LockedRow::Updated(tuple.to_vec()))
    }

    fn lock_key(&self, txn: TxnId, table: TableId, key_hash: u64, mode: RowLockMode) -> Result<()> {
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        if !t.txns.contains_key(&txn.0) {
            return Err(unknown_txn(txn));
        }
        // Serializes concurrent writers of the same UNIQUE/PRIMARY KEY value: the second
        // same-key writer aborts at lock time, before its uniqueness scan, closing the snapshot
        // race that would otherwise admit a duplicate under any isolation level.
        t.lock_table_intention(txn.0, table.0)?;
        t.acquire_lock(
            txn.0,
            LockId::Key {
                table: table.0,
                hash: key_hash,
            },
            matches!(mode, RowLockMode::Exclusive),
        )
    }

    fn lock_table(&self, txn: TxnId, table: TableId, mode: TableLockMode) -> Result<()> {
        // The name, for a refusal's message, is read before `txns` (lock rank order).
        let label = {
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            table_label(&cat, table.0)
        };
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        if !t.txns.contains_key(&txn.0) {
            return Err(unknown_txn(txn));
        }
        // `ACCESS SHARE` coexists with row/key activity (all shared holds); `ACCESS EXCLUSIVE`
        // requires sole ownership, so it conflicts with every concurrent intention (row writes,
        // row/key locks) on the table, and a prepared transaction's refuses it with `55006`.
        match mode {
            TableLockMode::AccessShare => {
                t.acquire_lock(txn.0, LockId::Table { table: table.0 }, false)
            },
            TableLockMode::AccessExclusive => t.lock_table_for_ddl(txn.0, table.0, &label),
        }
    }

    fn create_table(&self, txn: TxnId, def: &TableDef) -> Result<TableId> {
        self.ensure_healthy()?;
        let tree = ClusteredTree::create(&*self.store)?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        if !self.txn_exists(txn.0)? {
            self.store.deallocate_page(tree.root())?;
            return Err(unknown_txn(txn));
        }
        // A non-public schema must have been created (`CREATE SCHEMA`) first — creating
        // into a missing namespace is rejected loudly, not silently landed in `public`.
        if def.schema != nusadb_core::PUBLIC_SCHEMA && !cat.ns_by_name.contains_key(&def.schema) {
            self.store.deallocate_page(tree.root())?;
            return Err(schema_error(&format!(
                "schema \"{}\" does not exist",
                def.schema
            )));
        }
        let key = (def.schema.clone(), def.name.clone());
        // A name another transaction is creating, renaming away or dropping is decided by that
        // transaction's outcome: retry rather than answer "exists" or take it from under a
        // rollback that would bring the old table back.
        if self.name_held_by_other(&cat, txn, &def.schema, &def.name)? {
            self.store.deallocate_page(tree.root())?;
            return Err(Error::SerializationConflict { txn });
        }
        if cat.by_name.contains_key(&key) {
            self.store.deallocate_page(tree.root())?;
            return Err(Error::TableExists {
                name: def.name.clone(),
            });
        }
        // A table created in a non-durable temp schema is itself non-durable: its ops are never
        // WAL-logged and it is excluded from the checkpoint image (so it never survives recovery).
        let durable = cat
            .ns_by_name
            .get(&def.schema)
            .is_none_or(|nid| !cat.nondurable_namespaces.contains(nid));
        // A durable table with a `json` column raises the format before it exists.
        // So does the table that marks SQL catalogs filing types by schema.
        if let Err(e) = self
            .allow_json_text(durable, &def.columns)
            .and_then(|()| self.allow_schema_type_names(durable, &def.schema, &def.name))
        {
            self.store.deallocate_page(tree.root())?;
            return Err(e);
        }
        let id = cat.next_table_id;
        cat.next_table_id += 1;
        let schema = TableSchema {
            id: TableId(id),
            schema: def.schema.clone(),
            name: def.name.clone(),
            columns: def.columns.clone(),
        };
        cat.tables.insert(
            id,
            TableState {
                schema: schema.clone(),
                root: AtomicU64::new(tree.root().0),
                approx_rows: AtomicU64::new(TableState::APPROX_UNINIT),
                churn_since_analyze: AtomicU64::new(0),
                purge_gen: AtomicU64::new(0),
                purge_clean_gen: AtomicU64::new(u64::MAX),
                write: Mutex::new(TableWrite::default()),
                schema_version: 0,
                schema_history: std::iter::once((0, schema)).collect(),
            },
        );
        cat.by_name.insert(key, id);
        if !durable {
            cat.nondurable_tables.insert(id);
        }
        Self::note_table_change(&cat, txn, id, None)?;
        self.push_undo(txn.0, UndoOp::CreatedTable { table: id })?;
        // Logged under the catalog write guard: DDL log order equals catalog apply order. `log_op`
        // is the single durability gate — it skips the WAL entirely for a non-durable (temp) table,
        // so the call is made unconditionally (no redundant outer `if durable`).
        self.log_op(
            &cat,
            &LoggedOp::CreateTable {
                txn: txn.0,
                table: id,
                def: def.clone(),
            },
        )?;
        Ok(TableId(id))
    }

    fn drop_table(&self, txn: TxnId, table: TableId) -> Result<()> {
        self.ensure_healthy()?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        if cat.tables.contains_key(&table.0) {
            self.lock_for_ddl(&cat, txn, table.0)?;
        }
        if let Some(t) = cat.tables.get(&table.0) {
            Self::note_table_change(&cat, txn, table.0, Some(&t.schema))?;
        }
        let state = cat
            .tables
            .remove(&table.0)
            .ok_or_else(|| table_not_found(table))?;
        cat.by_name
            .remove(&(state.schema.schema.clone(), state.schema.name.clone()));
        // Forget the version marks of tables that are gone for good: ids are never reused, and a
        // table whose drop may still roll back (this one included) is still recorded as changed
        // by a running transaction. The marks are few (one per altered table), so they are
        // checked first and the set of changed tables is only built when one may go.
        if cat
            .version_high_water
            .keys()
            .any(|id| !cat.tables.contains_key(id))
        {
            let changed = Self::tables_with_uncommitted_ddl(&cat)?;
            let catalog = &mut *cat;
            let live = &catalog.tables;
            catalog
                .version_high_water
                .retain(|id, _| live.contains_key(id) || changed.contains(id));
        }
        // The table's ANALYZE statistics go with it. Without this a dropped table's stats stay
        // in `cat.stats` under its (never-reused) id forever — and since checkpointing they are
        // baked into every image, so a `TRUNCATE` of an analyzed table (drop + recreate) accretes
        // one orphaned entry per truncate and the image grows without bound. Reuse the same
        // undo/redo the `ANALYZE` path uses so a rollback restores the stats and replay clears the
        // now-orphaned entry; a table that was never analyzed has no entry and pays nothing.
        let previous_stats = cat.stats.remove(&table.0);
        // Queue the tree for page reclamation; purge frees it once this txn settles, and the
        // rollback path (or a compensated savepoint rollback) removes the entry again.
        self.dropped
            .lock()
            .map_err(|_| poisoned())?
            .push(DroppedPages {
                txn: txn.0,
                root: state.root_id(),
                alive_root: None,
            });
        self.push_undo(
            txn.0,
            UndoOp::DroppedTable {
                table: table.0,
                state: Box::new(state),
            },
        )?;
        if previous_stats.is_some() {
            self.push_undo(
                txn.0,
                UndoOp::AnalyzedTable {
                    table: table.0,
                    previous: previous_stats.map(Box::new),
                },
            )?;
            self.log_op(
                &cat,
                &LoggedOp::ClearStats {
                    txn: txn.0,
                    table: table.0,
                },
            )?;
        }
        self.log_op(
            &cat,
            &LoggedOp::DropTable {
                txn: txn.0,
                table: table.0,
            },
        )?;
        // The non-durable marker is deliberately NOT cleared here. Dropping only removes the table
        // from `cat.tables` in memory; the drop is not durable until commit, and a rollback (full
        // abort or `ROLLBACK TO SAVEPOINT`) restores the table via `UndoOp::DroppedTable`. Clearing
        // the marker now would make that restored temp table look durable — `log_compensations` (or
        // any later write) would then log its DDL/rows to the WAL and it would survive recovery,
        // breaking the core invariant. Ids are monotonic and never reused, and the set is only ever
        // probed by `contains` for a live id, so leaving the id of a committed-dropped table in the
        // set is a harmless, bounded no-op. Rollback of a CREATE prunes its own id in `undo_ops`.
        Ok(())
    }

    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>> {
        self.lookup_table_in(nusadb_core::PUBLIC_SCHEMA, name)
    }

    fn list_tables(&self) -> Result<Vec<String>> {
        // The btree catalog is not versioned (creates/drops apply to the maps eagerly, undone on
        // rollback), so the map's contents already mirror `lookup_table`'s visibility. Sorted for
        // deterministic output.
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let mut names: Vec<String> = cat.tables.values().map(|t| t.schema.name.clone()).collect();
        names.sort();
        Ok(names)
    }

    fn list_tables_as_of(&self, txn: TxnId) -> Result<Vec<String>> {
        let mut names: Vec<String> = self
            .list_tables_qualified_as_of(txn)?
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        names.sort();
        Ok(names)
    }

    fn list_tables_qualified_as_of(&self, txn: TxnId) -> Result<Vec<(String, String)>> {
        // The live map, less what other running transactions created, altered or dropped (see
        // `uncommitted`). Each table reports its real `(schema, name)`.
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        self.tables_for(&cat, txn)
    }

    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(cat
            .by_name
            .get(&(schema.to_owned(), name.to_owned()))
            .and_then(|id| cat.tables.get(id))
            .map(|t| t.schema.clone()))
    }

    fn lookup_table_as_of(&self, txn: TxnId, name: &str) -> Result<Option<TableSchema>> {
        self.lookup_table_as_of_in(txn, nusadb_core::PUBLIC_SCHEMA, name)
    }

    fn lookup_table_as_of_in(
        &self,
        txn: TxnId,
        schema: &str,
        name: &str,
    ) -> Result<Option<TableSchema>> {
        // The catalog maps change in place at DDL time, so a change another transaction has not
        // committed is masked here with the committed state it replaced (see `uncommitted`).
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        self.resolve_table_for(&cat, txn, schema, name)
    }

    fn lookup_table_by_id_as_of(&self, txn: TxnId, table: TableId) -> Result<Option<TableSchema>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        self.table_by_id_for(&cat, txn, table.0)
    }

    fn alter_table(&self, txn: TxnId, table: TableId, op: &AlterOp) -> Result<()> {
        self.ensure_healthy()?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        if cat.tables.contains_key(&table.0) {
            self.lock_for_ddl(&cat, txn, table.0)?;
        }
        let (previous, previous_version) = {
            let t = cat
                .tables
                .get(&table.0)
                .ok_or_else(|| table_not_found(table))?;
            (t.schema.clone(), t.schema_version)
        };
        // Compute + validate the new schema (errors here leave state untouched).
        let mut new_schema = previous.clone();
        apply_alter(&mut new_schema, op)?;
        // A rename must not collide with another table in the same namespace, nor take a name
        // another transaction has not finished with.
        let renamed = new_schema.name != previous.name || new_schema.schema != previous.schema;
        // A `json` column added or retyped into a durable table raises the format first.
        self.allow_json_text(cat.table_is_durable(table.0), &new_schema.columns)?;
        self.allow_schema_type_names(
            cat.table_is_durable(table.0),
            &new_schema.schema,
            &new_schema.name,
        )?;
        if renamed && self.name_held_by_other(&cat, txn, &new_schema.schema, &new_schema.name)? {
            return Err(Error::SerializationConflict { txn });
        }
        if renamed
            && cat
                .by_name
                .contains_key(&(new_schema.schema.clone(), new_schema.name.clone()))
        {
            return Err(alter_error(&format!(
                "table {} already exists",
                new_schema.name
            )));
        }
        // Apply the (possible) rename to the by-name index.
        if previous.name != new_schema.name || previous.schema != new_schema.schema {
            cat.by_name
                .remove(&(previous.schema.clone(), previous.name.clone()));
            cat.by_name.insert(
                (new_schema.schema.clone(), new_schema.name.clone()),
                table.0,
            );
        }
        // Advance the schema version past any number a rolled-back ALTER already used; the old
        // version stays in the history.
        let new_version = previous_version
            .max(cat.version_high_water.get(&table.0).copied().unwrap_or(0))
            .checked_add(1)
            .ok_or_else(|| alter_error("schema version overflow"))?;
        cat.version_high_water.insert(table.0, new_version);
        Self::note_table_change(&cat, txn, table.0, Some(&previous))?;
        // Adding, dropping or retyping a column rewrites every row in the SQL layer.
        if matches!(
            op,
            AlterOp::AddColumn(_) | AlterOp::DropColumn { .. } | AlterOp::AlterColumnType { .. }
        ) {
            self.note_layout_change(&cat, txn, table.0)?;
        }
        if let Some(t) = cat.tables.get_mut(&table.0) {
            t.schema = new_schema.clone();
            t.schema_version = new_version;
            t.schema_history.insert(new_version, new_schema.clone());
        }
        self.push_undo(
            txn.0,
            UndoOp::AlteredSchema {
                table: table.0,
                previous: Box::new(previous),
                previous_version,
                new_version,
            },
        )?;
        self.log_op(
            &cat,
            &LoggedOp::AlterSchema {
                txn: txn.0,
                table: table.0,
                version: new_version,
                def: TableDef {
                    schema: new_schema.schema,
                    name: new_schema.name,
                    columns: new_schema.columns,
                },
            },
        )?;
        Ok(())
    }

    fn create_schema(&self, txn: TxnId, name: &str) -> Result<SchemaId> {
        self.ensure_healthy()?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        if cat.ns_by_name.contains_key(name) {
            return Err(schema_error(&format!("schema {name} already exists")));
        }
        let id = cat.next_namespace_id;
        cat.next_namespace_id += 1;
        cat.ns_by_name.insert(name.to_owned(), id);
        cat.namespaces.insert(id, name.to_owned());
        self.push_undo(
            txn.0,
            UndoOp::CreatedSchema {
                id,
                name: name.to_owned(),
            },
        )?;
        self.log_op(
            &cat,
            &LoggedOp::SchemaCreate {
                txn: txn.0,
                id,
                name: name.to_owned(),
            },
        )?;
        Ok(SchemaId(id))
    }

    fn create_temp_schema(&self, txn: TxnId, name: &str) -> Result<SchemaId> {
        self.ensure_healthy()?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        if cat.ns_by_name.contains_key(name) {
            return Err(schema_error(&format!("schema {name} already exists")));
        }
        let id = cat.next_namespace_id;
        cat.next_namespace_id += 1;
        cat.ns_by_name.insert(name.to_owned(), id);
        cat.namespaces.insert(id, name.to_owned());
        // Mark non-durable BEFORE any table is created in it, so `create_table` sees the temp schema
        // and makes its tables non-durable too.
        cat.nondurable_namespaces.insert(id);
        self.push_undo(
            txn.0,
            UndoOp::CreatedSchema {
                id,
                name: name.to_owned(),
            },
        )?;
        // Non-durable: no `SchemaCreate` is written to the WAL, and `emit_image` excludes it
        // from the checkpoint image, so it never survives recovery/restart.
        Ok(SchemaId(id))
    }

    fn drop_schema(&self, txn: TxnId, id: SchemaId, cascade: bool) -> Result<()> {
        self.ensure_healthy()?;
        // Collect the member tables first (releasing the guard) so RESTRICT can reject before
        // any mutation and CASCADE can drop them through the normal `drop_table` path.
        let (name, members) = {
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            if !self.txn_exists(txn.0)? {
                return Err(unknown_txn(txn));
            }
            let Some(name) = cat.namespaces.get(&id.0).cloned() else {
                return Err(schema_not_found(id));
            };
            let members: Vec<TableId> = cat
                .tables
                .values()
                .filter(|t| t.schema.schema == name)
                .map(|t| t.schema.id)
                .collect();
            (name, members)
        };
        if !members.is_empty() && !cascade {
            return Err(Error::DependentObjectsExist(format!(
                "schema \"{name}\" is not empty (use CASCADE to drop its {} table(s))",
                members.len()
            )));
        }
        // CASCADE: drop each member in the same transaction (re-latches internally), so the whole
        // DROP SCHEMA commits or rolls back atomically with the namespace removal.
        for table in members {
            self.drop_table(txn, table)?;
        }
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        let Some(name) = cat.namespaces.remove(&id.0) else {
            return Err(schema_not_found(id));
        };
        cat.ns_by_name.remove(&name);
        // The undo entry goes in before the log append, like every other write: a refused or
        // failed append then leaves a transaction whose rollback restores the namespace.
        // The non-durable marker is deliberately NOT cleared here — same reasoning as `drop_table`:
        // a rolled-back `DROP SCHEMA` restores the namespace via `UndoOp::DroppedSchema`, and a
        // cleared marker would make the restored temp schema (and any table recreated under it by a
        // compensation) look durable and survive recovery. A committed drop leaves a harmless,
        // bounded stale id; rollback of a CREATE prunes its own id in `undo_ops`.
        self.push_undo(
            txn.0,
            UndoOp::DroppedSchema {
                id: id.0,
                name: name.clone(),
            },
        )?;
        self.log_op(
            &cat,
            &LoggedOp::SchemaDrop {
                txn: txn.0,
                id: id.0,
                name,
            },
        )?;
        Ok(())
    }

    fn lookup_schema(&self, name: &str) -> Result<Option<SchemaId>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(cat.ns_by_name.get(name).copied().map(SchemaId))
    }

    fn list_schemas(&self) -> Result<Vec<(SchemaId, String)>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(cat
            .namespaces
            .iter()
            .map(|(&id, name)| (SchemaId(id), name.clone()))
            .collect())
    }

    fn insert_batch(&self, txn: TxnId, table: TableId, tuples: &[Vec<u8>]) -> Result<Vec<Tid>> {
        self.ensure_healthy()?;
        // The loop this amortizes does nothing for zero rows, so neither may the batch: no
        // ceiling check, no lock intention, no empty log record.
        if tuples.is_empty() {
            return Ok(Vec::new());
        }
        // Everything that can refuse the batch is checked before anything is written, so the
        // common failures leave nothing to unwind. A failure after writing began (an internal
        // tree or log error) leaves the written prefix in the transaction with its undo entries
        // pushed — exactly the state the same failing loop of single inserts leaves — and
        // rollback removes it. Two deliberate batch-shaped divergences, both stricter or
        // coarser but never wrong: the resident ceiling is consulted once for the whole batch
        // rather than per row, and the writer latch is held for the whole batch, so another
        // writer to this table waits for the statement instead of interleaving row by row.
        for tuple in tuples {
            if tuple.len() > MAX_USER_TUPLE {
                return Err(tuple_too_large(tuple.len()));
            }
        }
        self.check_resident_memory(tuples.iter().map(|t| t.len() as u64).sum())?;
        let total: u64 = tuples
            .iter()
            .map(|t| t.len() as u64 + PER_ROW_WRITE_OVERHEAD)
            .sum();
        self.charge_txn_memory(txn.0, total)?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let t = cat
            .tables
            .get(&table.0)
            .ok_or_else(|| self.missing_table(&cat, txn, table))?;
        {
            let mut txns = self.txns.lock().map_err(|_| poisoned())?;
            if !txns.txns.contains_key(&txn.0) {
                return Err(unknown_txn(txn));
            }
            txns.lock_table_intention(txn.0, table.0)?;
        }
        // One writer-latch acquisition and one log record for the whole batch — the two per-row
        // costs the attribution measured largest on bulk loads. Row ids are minted consecutively,
        // so the clustered tree receives an ascending key run.
        let mut w = t.write_rows()?;
        let first_row_id = w.next_row_id;
        w.next_row_id += tuples.len() as u64;
        let mut tree = ClusteredTree::open(&*self.store, t.root_id());
        let mut tids = Vec::with_capacity(tuples.len());
        let mut undo = UndoLog::for_run(tuples.len());
        for (i, tuple) in tuples.iter().enumerate() {
            let row_id = first_row_id + i as u64;
            let value = mvcc::encode_row(RowMeta::fresh(txn.0), tuple);
            if let Err(e) = self.guarded(tree.insert(row_id, &value)) {
                // The rows written so far keep their undo entries, as the loop of single inserts
                // left them.
                let _ = self.push_undo_run(txn.0, undo);
                return Err(e);
            }
            // Publish the root per row, exactly as the loop of single inserts does, so a failure
            // part-way never discards a root move a split already made.
            t.set_root(tree.root());
            undo.push(UndoOp::Inserted {
                table: table.0,
                row_id,
            });
            tids.push(tid_of(row_id));
        }
        // One transaction-lock acquisition for the batch's undo entries, in row order, pushed
        // before the log append so a failed append leaves them for rollback.
        self.push_undo_run(txn.0, undo)?;
        // Built from the borrowed tuples — no deep clone of the statement's rows while the
        // writer latch is held. Skipped for a non-durable (temp) table. The batch is logged in
        // runs of at most `BATCH_LOG_BYTES` of tuple bytes: rows may be megabytes each, and one
        // record holding the whole batch could exceed what a reader accepts, which would make the
        // log unreadable after the fact. Recovery replays consecutive batch records in order.
        if cat.table_is_durable(table.0) {
            let mut start = 0_usize;
            while start < tuples.len() {
                let mut end = start;
                let mut bytes = 0_usize;
                while end < tuples.len() {
                    // Each row costs its bytes plus the 4-byte length the record frames it with,
                    // so a run of tiny rows is bounded too.
                    let next = tuples.get(end).map_or(0, Vec::len) + 4;
                    if end > start && bytes + next > BATCH_LOG_BYTES {
                        break;
                    }
                    bytes += next;
                    end += 1;
                }
                let offset = u64::try_from(start).map_err(|_| poisoned())?;
                self.log(&wal::insert_batch_record(
                    txn.0,
                    table.0,
                    first_row_id + offset,
                    tuples.get(start..end).unwrap_or(&[]),
                ))?;
                start = end;
            }
        }
        Ok(tids)
    }

    fn insert(&self, txn: TxnId, table: TableId, tuple: &[u8]) -> Result<Tid> {
        self.ensure_healthy()?;
        if tuple.len() > MAX_USER_TUPLE {
            return Err(tuple_too_large(tuple.len()));
        }
        // Bound what the engine holds before growing it: once changed pages plus index entries have
        // reached the configured ceiling, refuse a new row (a no-op when no ceiling is set). This
        // bounds the streamed-bulk-load case the per-transaction ceiling misses: many small committed
        // batches, each under the per-transaction limit but accumulating. `insert` and `update` are
        // gated; `DELETE`/`TRUNCATE` stay available to free space at the ceiling.
        self.check_resident_memory(tuple.len() as u64)?;
        // Bound this transaction's uncommitted write memory before mutating anything, so an
        // oversized bulk load aborts loudly rather than OOM-killing the server (no-op when no
        // limit is configured). Charge the real retained footprint (logical bytes + fixed per-row
        // overhead), not just `tuple.len()`, so a flood of narrow rows is bounded too.
        self.charge_txn_memory(txn.0, tuple.len() as u64 + PER_ROW_WRITE_OVERHEAD)?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let t = cat
            .tables
            .get(&table.0)
            .ok_or_else(|| self.missing_table(&cat, txn, table))?;
        {
            // A row write holds the shared table intention, so `LOCK TABLE ACCESS EXCLUSIVE`
            // genuinely excludes concurrent writers.
            let mut txns = self.txns.lock().map_err(|_| poisoned())?;
            if !txns.txns.contains_key(&txn.0) {
                return Err(unknown_txn(txn));
            }
            txns.lock_table_intention(txn.0, table.0)?;
        }
        // The per-table writer latch spans mint → tree write → undo push → WAL append, so
        // same-table row ops are totally ordered and the log mirrors that order.
        let mut w = t.write_rows()?;
        let row_id = w.next_row_id;
        w.next_row_id += 1;
        let value = mvcc::encode_row(RowMeta::fresh(txn.0), tuple);
        let mut tree = ClusteredTree::open(&*self.store, t.root_id());
        self.guarded(tree.insert(row_id, &value))?;
        t.set_root(tree.root());
        self.push_undo(
            txn.0,
            UndoOp::Inserted {
                table: table.0,
                row_id,
            },
        )?;
        self.log_op(
            &cat,
            &LoggedOp::Insert {
                txn: txn.0,
                table: table.0,
                row_id,
                tuple: tuple.to_vec(),
            },
        )?;
        Ok(tid_of(row_id))
    }

    fn update(&self, txn: TxnId, table: TableId, tid: Tid, tuple: &[u8]) -> Result<Tid> {
        self.ensure_healthy()?;
        if tuple.len() > MAX_USER_TUPLE {
            return Err(tuple_too_large(tuple.len()));
        }
        self.drain_open_scans(txn, Some(table))?;
        // Charge the new version's real footprint against the per-transaction ceiling (see `insert`).
        self.charge_txn_memory(txn.0, tuple.len() as u64 + PER_ROW_WRITE_OVERHEAD)?;
        // The resident ceiling is enforced here, before the tree is touched: the page store
        // never refuses part way through a split, so the refusal belongs at the boundary.
        self.check_resident_memory(tuple.len() as u64)?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let t = cat
            .tables
            .get(&table.0)
            .ok_or_else(|| self.missing_table(&cat, txn, table))?;
        {
            // A row write holds the shared table intention — and the row's EXCLUSIVE lock, the
            // same lock an explicit `FOR UPDATE` takes. Without it a writer would sail past a
            // held row lock (MVCC admission alone only sees other *writers*), silently defeating
            // the lost-update protection the lock promises. No-wait: a held lock is an immediate
            // conflict; re-acquisition by the locking transaction itself is free.
            let mut txns = self.txns.lock().map_err(|_| poisoned())?;
            if !txns.txns.contains_key(&txn.0) {
                return Err(unknown_txn(txn));
            }
            txns.lock_table_intention(txn.0, table.0)?;
            txns.acquire_lock(
                txn.0,
                LockId::Row {
                    table: table.0,
                    page: tid.page.0,
                    slot: tid.slot.0,
                },
                true,
            )?;
        }
        let row_id = row_id_of(tid);
        // Under the table latch: read the newest version, admit, park, install, log — one
        // atomic same-table step (two admitted writers over one row are impossible). The tree
        // opens AFTER the latch: only latch holders move the root, so it cannot go stale here.
        let _w = t.write_rows()?;
        let mut tree = ClusteredTree::open(&*self.store, t.root_id());
        let old_value = tree.get(row_id)?.ok_or_else(|| tuple_not_found(tid))?;
        let (old_meta, old_tuple) =
            mvcc::decode_row(&old_value).ok_or_else(|| corrupt_row(row_id))?;
        // Admission consults the txn domain AFTER the newest version was read under the table
        // latch: its writer, if concurrent, is still active or already ended — either way the
        // point queries see it (never the reverse race).
        self.txns
            .lock()
            .map_err(|_| poisoned())?
            .admit_write(txn.0, old_meta, tid)?;
        // Park the superseded version BEFORE installing the new one, so a chain-walking reader
        // that sees the new leaf always finds the parked version. A freed slot is reused before
        // the arena grows.
        let parked = UndoVersion {
            meta: old_meta,
            tuple: old_tuple.to_vec(),
        };
        let undo_idx = {
            let mut undo = self.reclaim.write()?;
            if let Some(i) = undo.free.pop() {
                if let Some(slot) = undo.arena.get_mut(usize::try_from(i).unwrap_or(usize::MAX)) {
                    *slot = Some(parked);
                }
                i
            } else {
                undo.arena.push(Some(parked));
                u64::try_from(undo.arena.len().saturating_sub(1)).unwrap_or(mvcc::NO_UNDO)
            }
        };
        let new_value = mvcc::encode_row(
            RowMeta {
                xmin: txn.0,
                xmax: mvcc::NO_XMAX,
                undo: undo_idx,
            },
            tuple,
        );
        let retired = self.guarded(tree.update(row_id, &new_value))?;
        t.set_root(tree.root());
        self.retire_pages(txn.0, retired)?;
        self.push_undo(
            txn.0,
            UndoOp::Updated {
                table: table.0,
                row_id,
                old: old_value,
                undo_idx,
            },
        )?;
        self.log_op(
            &cat,
            &LoggedOp::Update {
                txn: txn.0,
                table: table.0,
                row_id,
                tuple: tuple.to_vec(),
            },
        )?;
        // The row keeps its address (its row-id) across versions.
        Ok(tid)
    }

    fn delete(&self, txn: TxnId, table: TableId, tid: Tid) -> Result<()> {
        self.ensure_healthy()?;
        self.drain_open_scans(txn, Some(table))?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let t = cat
            .tables
            .get(&table.0)
            .ok_or_else(|| self.missing_table(&cat, txn, table))?;
        {
            // A row write holds the shared table intention — and the row's exclusive lock, for
            // the same reason as `update`: a held `FOR UPDATE` lock must make a concurrent
            // delete conflict rather than sail past it.
            let mut txns = self.txns.lock().map_err(|_| poisoned())?;
            if !txns.txns.contains_key(&txn.0) {
                return Err(unknown_txn(txn));
            }
            txns.lock_table_intention(txn.0, table.0)?;
            txns.acquire_lock(
                txn.0,
                LockId::Row {
                    table: table.0,
                    page: tid.page.0,
                    slot: tid.slot.0,
                },
                true,
            )?;
        }
        let row_id = row_id_of(tid);
        // The tree opens AFTER the latch: only latch holders move the root (see `update`).
        let _w = t.write_rows()?;
        let tree = ClusteredTree::open(&*self.store, t.root_id());
        let old_value = tree.get(row_id)?.ok_or_else(|| tuple_not_found(tid))?;
        let (meta, old_tuple) = mvcc::decode_row(&old_value).ok_or_else(|| corrupt_row(row_id))?;
        // Charge the old row retained in the undo log against the per-transaction ceiling before
        // mutating anything — a mass `DELETE` in one transaction grows the undo log by one old-row
        // copy per row, so it is bounded like `insert`/`update` (no-op when no limit is configured).
        // `old_value` already includes the MVCC header; add the fixed per-row overhead for parity
        // with `insert`/`update`.
        self.charge_txn_memory(txn.0, old_value.len() as u64 + PER_ROW_WRITE_OVERHEAD)?;
        self.txns
            .lock()
            .map_err(|_| poisoned())?
            .admit_write(txn.0, meta, tid)?;
        // Delete stamps xmax in place: old snapshots keep seeing the row, the deleter (once
        // committed) hides it from newer views. Purge reclaims the entry.
        let new_value = mvcc::encode_row(
            RowMeta {
                xmin: meta.xmin,
                xmax: txn.0,
                undo: meta.undo,
            },
            old_tuple,
        );
        // Only the version header changes: rewrite it in place, chain and all untouched.
        let header = new_value
            .get(..mvcc::META)
            .ok_or_else(|| corrupt_row(row_id))?;
        self.guarded(tree.update_prefix(row_id, header))?;
        t.set_root(tree.root());
        self.push_undo(
            txn.0,
            UndoOp::Deleted {
                table: table.0,
                row_id,
                old: old_value,
            },
        )?;
        self.log_op(
            &cat,
            &LoggedOp::Delete {
                txn: txn.0,
                table: table.0,
                row_id,
            },
        )?;
        Ok(())
    }

    fn scan(&self, txn: TxnId, table: TableId) -> Result<Box<dyn TupleScan>> {
        self.ensure_healthy()?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let t = cat
            .tables
            .get(&table.0)
            .ok_or_else(|| self.missing_table(&cat, txn, table))?;
        self.check_read_snapshot(&cat, txn, table.0)?;
        let (view, serializable, registration) = {
            let txns = self.txns.lock().map_err(|_| poisoned())?;
            let level = txns
                .txns
                .get(&txn.0)
                .map(|t| t.level)
                .ok_or_else(|| unknown_txn(txn))?;
            let view = txns.view_for(txn.0)?;
            let serializable = matches!(level, IsolationLevel::Serializable);
            // A streaming scan registers its view before `txns` is released, so no purge
            // snapshot can fall between the view being taken and it being pinned.
            let registration = if serializable {
                None
            } else {
                let mut pin = view.clone();
                pin.active.insert(txn.0);
                pin.own = u64::MAX;
                let state = Arc::new(Mutex::new(StreamState {
                    store: Arc::clone(&self.store),
                    reclaim: Arc::clone(&self.reclaim),
                    view: view.clone(),
                    root: t.root_id(),
                    end: 0,
                    cursor: 0,
                    done: false,
                    broken: false,
                    buffered: std::collections::VecDeque::new(),
                    index: None,
                }));
                let key = ScanViews::register(
                    &self.scan_views,
                    OpenScan {
                        pin,
                        txn: txn.0,
                        table: table.0,
                        index: false,
                        state: Arc::downgrade(&state),
                    },
                )?;
                Some((key, state))
            };
            (view, serializable, registration)
        };
        // Outside SERIALIZABLE the rows stream: the scan reads the tree a batch at a time from
        // the row id after the last one it read, so a table larger than memory never sits in
        // memory whole. A SERIALIZABLE scan records every row it reads for the commit-time
        // antidependency check, so it keeps reading the table whole at open.
        if let Some((key, state)) = registration {
            // The scan exists from here on, so its registration is removed however this ends.
            let scan = StreamScan {
                state,
                views: Arc::clone(&self.scan_views),
                key,
            };
            // Row ids only grow: every row inserted after this point gets an id at or past this
            // one, so the scan stops there and never reads a row inserted after it opened. An
            // update or delete keeps the row's id; those are handled by draining the scan before
            // its own transaction writes the table. (Read after the view: load-bearing.)
            let end = t.write.lock().map_err(|_| poisoned())?.next_row_id;
            scan.state.lock().map_err(|_| poisoned())?.end = end;
            return Ok(Box::new(scan));
        }
        // Latch-free tree walk under the reclamation gate: B-link keeps a concurrent split
        // structurally safe, MVCC stamps hide uncommitted versions, and holding `read` on the
        // gate keeps every undo slot this walk can reach pinned (purge holds `write` to free).
        // Visitor walk (single-copy): each visible tuple is copied exactly once, from the
        // leaf's page buffer straight into its `Arc` — no per-row `Vec` in between.
        let mut rows: Vec<(Tid, SharedTuple)> = Vec::new();
        let mut read_ids: Vec<u64> = Vec::new();
        {
            let undo = self.reclaim.read()?;
            let tree = ClusteredTree::open(&*self.store, t.root_id());
            let mut scratch = Vec::new();
            tree.scan_stored_with(|row_id, stored, overflow| {
                let (meta, _) = mvcc::decode_row(stored).ok_or_else(|| corrupt_row(row_id))?;
                let visible = match mvcc::visible_version(meta, &undo.arena, &view) {
                    Some(mvcc::Visible::Head) => {
                        head_tuple(&tree, row_id, stored, overflow, &mut scratch)?
                    },
                    Some(mvcc::Visible::Arena(tuple)) => tuple,
                    None => return Ok(()),
                };
                rows.push((tid_of(row_id), SharedTuple::from(visible)));
                if serializable {
                    read_ids.push(row_id);
                }
                Ok(())
            })?;
        }
        // Record the read set for a SERIALIZABLE transaction: the individual rows (so a later
        // concurrent modification of one aborts this txn at commit) and the table as a full-scan
        // predicate (so a later concurrent INSERT of a new matching row — a phantom — aborts it too,
        // even when the scan saw no rows yet).
        if serializable
            && let Some(state) = self
                .txns
                .lock()
                .map_err(|_| poisoned())?
                .txns
                .get_mut(&txn.0)
        {
            state.predicate_reads.insert(table.0);
            state
                .reads
                .extend(read_ids.into_iter().map(|row_id| (table.0, row_id)));
        }
        Ok(Box::new(VecScan {
            rows: rows.into_iter(),
        }))
    }

    fn scan_committed(&self, txn: TxnId, table: TableId) -> Result<Box<dyn TupleScan>> {
        self.ensure_healthy()?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let t = cat
            .tables
            .get(&table.0)
            .ok_or_else(|| self.missing_table(&cat, txn, table))?;
        // A uniqueness/constraint check must see the LATEST committed state plus this
        // transaction's own writes — never its frozen snapshot: under REPEATABLE READ /
        // SERIALIZABLE a snapshot scan would miss a row a concurrent transaction committed after
        // this one began, letting a duplicate key commit. A fresh view is exactly that state.
        // No SERIALIZABLE read tracking: this is a system constraint scan, not a user
        // observation (the discipline carried over from the predecessor engine).
        let view = {
            let txns = self.txns.lock().map_err(|_| poisoned())?;
            if !txns.txns.contains_key(&txn.0) {
                return Err(unknown_txn(txn));
            }
            txns.fresh_view(txn.0)
        };
        let undo = self.reclaim.read()?;
        let tree = ClusteredTree::open(&*self.store, t.root_id());
        // Visitor walk (single-copy), same as `scan`.
        let mut rows: Vec<(Tid, SharedTuple)> = Vec::new();
        let mut scratch = Vec::new();
        tree.scan_stored_with(|row_id, stored, overflow| {
            let (meta, _) = mvcc::decode_row(stored).ok_or_else(|| corrupt_row(row_id))?;
            let visible = match mvcc::visible_version(meta, &undo.arena, &view) {
                Some(mvcc::Visible::Head) => {
                    head_tuple(&tree, row_id, stored, overflow, &mut scratch)?
                },
                Some(mvcc::Visible::Arena(tuple)) => tuple,
                None => return Ok(()),
            };
            rows.push((tid_of(row_id), SharedTuple::from(visible)));
            Ok(())
        })?;
        Ok(Box::new(VecScan {
            rows: rows.into_iter(),
        }))
    }

    fn vacuum(&self) -> Result<usize> {
        // `VACUUM`'s btree equivalent is a purge pass: report the reclaimed version count
        // (superseded chain versions freed plus dead rows physically removed).
        let stats = self.purge()?;
        Ok(stats.versions_reclaimed + stats.rows_removed)
    }

    fn checkpoint(&self) -> Result<()> {
        // Expose the engine's own stop-the-world checkpoint through the treaty. `Self::checkpoint`
        // resolves to the inherent method (inherent methods win over a trait method of the same
        // name in path resolution), so this is not a recursive call into this trait method; the
        // inherent one refuses with a would-block error when a transaction is active.
        Self::checkpoint(self)
    }

    fn table_page_count(&self, table: nusadb_core::TableId) -> Result<Option<u64>> {
        Self::table_page_count(self, table)
    }

    fn index_page_count(&self, index: nusadb_core::IndexId) -> Result<Option<u64>> {
        Self::index_page_count(self, index)
    }

    fn request_full_rewrite(&self) -> Result<()> {
        // The inherent method, as for `checkpoint` above.
        Self::request_full_rewrite(self);
        Ok(())
    }

    fn create_sequence(&self, txn: TxnId, def: &SequenceDef) -> Result<SequenceId> {
        self.ensure_healthy()?;
        // Rank order: the txn check (rank 6) precedes the sequence latch (rank 7).
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        // A name another transaction dropped is not free until that transaction ends: its
        // rollback would put the old sequence back under it. Whether the dropper is still running
        // is asked of the transaction domain, which ranks before the sequence latch, so the
        // latch is let go for the question and the reservation re-read after.
        let reserved_by = {
            let seqs = self.seqs.lock().map_err(|_| poisoned())?;
            seqs.pending_drops
                .get(&def.name)
                .map(|(owner, _)| *owner)
                .filter(|owner| *owner != txn.0)
        };
        if let Some(owner) = reserved_by {
            if self.txn_exists(owner)? {
                return Err(Error::SerializationConflict { txn });
            }
            let mut seqs = self.seqs.lock().map_err(|_| poisoned())?;
            if seqs.pending_drops.get(&def.name).map(|(o, _)| *o) == Some(owner) {
                seqs.pending_drops.remove(&def.name);
            }
        }
        let id = {
            let mut seqs = self.seqs.lock().map_err(|_| poisoned())?;
            if seqs
                .pending_drops
                .get(&def.name)
                .is_some_and(|(owner, _)| *owner != txn.0)
            {
                return Err(Error::SerializationConflict { txn });
            }
            if seqs.seq_by_name.contains_key(&def.name) {
                return Err(sequence_error(&format!(
                    "sequence {} already exists",
                    def.name
                )));
            }
            let id = seqs.next_sequence_id;
            seqs.next_sequence_id += 1;
            seqs.seq_by_name.insert(def.name.clone(), id);
            seqs.sequences.insert(
                id,
                SequenceState {
                    def: def.clone(),
                    current: None,
                    reserved: None,
                },
            );
            // Logged at once (non-transactional create), under the sequence latch so the log
            // order of sequence records matches the apply order; RAM is rolled back if the append
            // fails, so memory never runs ahead of the log. It is not synced on its own: what can
            // let it escape is synced after it in the log (the creating transaction's commit, a
            // value drawn from the sequence before it is handed out, the drop a rollback logs).
            if let Err(e) = self.log(
                &LoggedOp::SeqCreate {
                    id,
                    def: def.clone(),
                }
                .to_record(),
            ) {
                seqs.sequences.remove(&id);
                seqs.seq_by_name.remove(&def.name);
                return Err(e);
            }
            id
        };
        // The sequence OBJECT still rolls back with its transaction (a rolled-back
        // `CREATE TABLE ... SERIAL` leaves no phantom sequence): the undo drops it from memory
        // and the rollback path appends the neutralizing SeqDrop.
        self.push_undo(
            txn.0,
            UndoOp::CreatedSequence {
                id,
                name: def.name.clone(),
            },
        )?;
        Ok(SequenceId(id))
    }

    fn drop_sequence(&self, txn: TxnId, id: SequenceId) -> Result<()> {
        self.ensure_healthy()?;
        // Rank order: the txn check (rank 6) precedes the sequence latch (rank 7).
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        let state = {
            let mut seqs = self.seqs.lock().map_err(|_| poisoned())?;
            let state = seqs
                .sequences
                .get(&id.0)
                .cloned()
                .ok_or_else(|| sequence_not_found(id))?;
            // Transactional, unlike the create: the record carries the transaction, so recovery
            // applies it only once the transaction committed, and a rollback restores the
            // sequence from the undo below. A rolled-back `DROP TABLE` of a serial column would
            // otherwise come back without the sequence its default draws from. Logged before
            // memory changes, so a failed append leaves the sequence untouched.
            self.log(
                &LoggedOp::SeqDrop {
                    txn: txn.0,
                    id: id.0,
                }
                .to_record(),
            )?;
            seqs.sequences.remove(&id.0);
            seqs.release_name(&state.def.name, id.0);
            let entry = seqs
                .pending_drops
                .entry(state.def.name.clone())
                .or_insert((txn.0, 0));
            // A stale entry of a committed transaction is replaced by this one.
            if entry.0 != txn.0 {
                *entry = (txn.0, 0);
            }
            entry.1 += 1;
            state
        };
        self.push_undo(
            txn.0,
            UndoOp::DroppedSequence {
                id: id.0,
                state: Box::new(state),
            },
        )?;
        Ok(())
    }

    fn lookup_sequence(&self, name: &str) -> Result<Option<SequenceId>> {
        let seqs = self.seqs.lock().map_err(|_| poisoned())?;
        Ok(seqs.seq_by_name.get(name).copied().map(SequenceId))
    }

    fn sequence_next(&self, id: SequenceId) -> Result<i64> {
        self.ensure_healthy()?;
        if self.is_standby() {
            return Err(Error::ReadOnly(
                "this server is a standby; sequences advance on the primary".to_owned(),
            ));
        }
        let mut seqs = self.seqs.lock().map_err(|_| poisoned())?;
        let seq = seqs
            .sequences
            .get_mut(&id.0)
            .ok_or_else(|| sequence_not_found(id))?;
        let prior = seq.current;
        let next = advance_sequence(seq)?;
        let up = seq.def.increment >= 0;
        // A value inside the block the log already holds is handed out from memory. A step that
        // wraps around (a cycling sequence) starts a new block.
        let wrapped = prior.is_some_and(|p| if up { next <= p } else { next >= p });
        let covered = !wrapped
            && seq
                .reserved
                .is_some_and(|end| if up { next <= end } else { next >= end });
        if covered {
            return Ok(next);
        }
        let end = reserve_end(&seq.def, next);
        // Fsync the block's end under the sequence latch (concurrent nextvals serialize, the
        // logged value is monotonic, and the group coordinator still shares the fsync with
        // concurrent commits) BEFORE returning the value: recovery resumes after the block, so a
        // crash after the return can never hand the same number out twice, and skips at most the
        // block's unused values. Memory rolls back if the append fails.
        if let Err(e) = self.log_durable(
            &LoggedOp::SeqSet {
                id: id.0,
                value: end,
            }
            .to_record(),
        ) {
            if let Some(seq) = seqs.sequences.get_mut(&id.0) {
                seq.current = prior;
            }
            return Err(e);
        }
        if let Some(seq) = seqs.sequences.get_mut(&id.0) {
            seq.reserved = (end != next).then_some(end);
        }
        Ok(next)
    }

    fn sequence_current(&self, id: SequenceId) -> Result<i64> {
        let seqs = self.seqs.lock().map_err(|_| poisoned())?;
        let current = seqs
            .sequences
            .get(&id.0)
            .ok_or_else(|| sequence_not_found(id))?
            .current;
        current.ok_or_else(|| sequence_error("currval is not yet defined (call nextval first)"))
    }

    fn sequence_set(&self, id: SequenceId, value: i64) -> Result<()> {
        self.ensure_healthy()?;
        let mut seqs = self.seqs.lock().map_err(|_| poisoned())?;
        let seq = seqs
            .sequences
            .get_mut(&id.0)
            .ok_or_else(|| sequence_not_found(id))?;
        let (prior, prior_reserved) = (seq.current, seq.reserved);
        seq.current = Some(value);
        seq.reserved = None;
        if let Err(e) = self.log_durable(&LoggedOp::SeqSet { id: id.0, value }.to_record()) {
            if let Some(seq) = seqs.sequences.get_mut(&id.0) {
                seq.current = prior;
                seq.reserved = prior_reserved;
            }
            return Err(e);
        }
        Ok(())
    }

    fn alter_sequence(&self, txn: TxnId, id: SequenceId, change: &SequenceChange) -> Result<()> {
        self.ensure_healthy()?;
        // Rank order: the txn check (rank 6) precedes the sequence latch (rank 7).
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        let mut seqs = self.seqs.lock().map_err(|_| poisoned())?;
        let seq = seqs
            .sequences
            .get_mut(&id.0)
            .ok_or_else(|| sequence_not_found(id))?;
        let prior_def = seq.def.clone();
        let prior_current = seq.current;
        let prior_reserved = seq.reserved;

        // Build the new definition from the requested changes, then validate the result as a whole.
        let mut def = prior_def.clone();
        if let Some(v) = change.increment {
            def.increment = v;
        }
        if let Some(v) = change.min_value {
            def.min_value = v;
        }
        if let Some(v) = change.max_value {
            def.max_value = v;
        }
        if let Some(v) = change.start {
            def.start = v;
        }
        if let Some(v) = change.cycle {
            def.cycle = v;
        }
        if def.increment == 0 {
            return Err(sequence_error("sequence INCREMENT must not be zero"));
        }
        if def.min_value > def.max_value {
            return Err(sequence_error("sequence MINVALUE must not exceed MAXVALUE"));
        }
        if def.start < def.min_value || def.start > def.max_value {
            return Err(sequence_error(
                "sequence START must be between MINVALUE and MAXVALUE",
            ));
        }

        // A RESTART repositions the counter so the next advance returns the target. The model's
        // counter holds the last value handed out (next = current + increment), so store
        // `target - increment`; `RESTART` with no value returns to the (possibly new) start.
        let new_current = match change.restart {
            None => None,
            Some(SequenceRestart::To(target)) => Some(
                target
                    .checked_sub(def.increment)
                    .ok_or_else(|| sequence_error("sequence RESTART value out of range"))?,
            ),
            Some(SequenceRestart::ToStart) => Some(
                def.start
                    .checked_sub(def.increment)
                    .ok_or_else(|| sequence_error("sequence RESTART value out of range"))?,
            ),
        };
        let def_changed = def != prior_def;

        // Apply in memory first (ends the `seq` borrow), then make durable — restoring memory if the
        // log append fails, so RAM never runs ahead of the log. Definition change and RESTART travel
        // in ONE `SeqAlter` record, so a failed ALTER persists neither half (atomic under a crash,
        // unlike two separate records). A pure RESTART (no def change) rides as a `SeqSet`, and a
        // no-op ALTER (e.g. `CACHE` only) logs nothing.
        seq.def = def.clone();
        if let Some(cur) = new_current {
            seq.current = Some(cur);
        }
        // A logged record replaces the reserved block: it holds the counter itself. A new
        // definition logs the counter with it, so a lower bound or another increment does not
        // resume from a block reserved under the old one.
        let logged_current = if def_changed {
            new_current.or(prior_current)
        } else {
            new_current
        };
        if def_changed || new_current.is_some() {
            seq.reserved = None;
        }
        let record = if def_changed {
            Some(
                LoggedOp::SeqAlter {
                    id: id.0,
                    def,
                    current: logged_current,
                }
                .to_record(),
            )
        } else {
            new_current.map(|cur| {
                LoggedOp::SeqSet {
                    id: id.0,
                    value: cur,
                }
                .to_record()
            })
        };
        if let Some(record) = record
            && let Err(e) = self.log_durable(&record)
        {
            if let Some(seq) = seqs.sequences.get_mut(&id.0) {
                seq.def = prior_def;
                seq.current = prior_current;
                seq.reserved = prior_reserved;
            }
            return Err(e);
        }
        Ok(())
    }

    fn create_index(&self, txn: TxnId, def: &IndexDef) -> Result<IndexId> {
        self.ensure_healthy()?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        if !cat.tables.contains_key(&def.table.0) {
            return Err(table_not_found(def.table));
        }
        let key = cat.index_name_key(def);
        if cat.idx_by_name.contains_key(&key) {
            return Err(Error::IndexExists {
                name: def.name.clone(),
            });
        }
        // An index built while another transaction has unfinished writes on the table would miss
        // them: the build only sees committed rows, and those writes were not indexed into it.
        self.lock_for_ddl(&cat, txn, def.table.0)?;
        self.allow_repeated_index_name(&cat, def.table.0, &key)?;
        let id = cat.next_index_id;
        cat.next_index_id += 1;
        cat.idx_by_name.insert(key, id);
        Self::note_index_created(&cat, txn, id)?;
        self.note_layout_change(&cat, txn, def.table.0)?;
        cat.indexes.insert(
            id,
            IndexState {
                def: def.clone(),
                // Complete from birth: the creating statement backfills existing rows in the same
                // transaction, and every later write maintains the entries.
                complete: true,
                data: Arc::new(RwLock::new(IndexData::create(&self.store)?)),
            },
        );
        self.push_undo(txn.0, UndoOp::CreatedIndex { index: id })?;
        self.log_op(
            &cat,
            &LoggedOp::CreateIndex {
                txn: txn.0,
                index: id,
                def: def.clone(),
            },
        )?;
        Ok(IndexId(id))
    }

    fn drop_index(&self, txn: TxnId, id: IndexId) -> Result<()> {
        self.ensure_healthy()?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        if let Some(table) = cat.indexes.get(&id.0).map(|i| i.def.table.0) {
            self.lock_for_ddl(&cat, txn, table)?;
        }
        // An index a constraint holds goes only with that constraint (`drop_constraint` removes
        // the constraint's record before it drops the index).
        if let Some((index, constraint)) = constraint_holding(&cat, id.0) {
            return Err(Error::DependentObjectsExist(format!(
                "cannot drop index {index} because constraint {constraint} requires it; drop the \
                 constraint instead"
            )));
        }
        let state = cat
            .indexes
            .remove(&id.0)
            .ok_or_else(|| index_not_found(id))?;
        // Resolve durability from the parent table BEFORE the index leaves `cat.indexes`: once it is
        // removed, `log_op`'s `index_is_durable` (which looks the index up in `cat.indexes`) can no
        // longer see it and would default to durable. Unlike `create_table`, this outer gate is not
        // redundant with `log_op` — it is the only place the parent link is still resolvable, so a
        // temp-table index correctly skips the WAL here.
        let parent_durable = cat.table_is_durable(state.def.table.0);
        cat.forget_index_name(id.0);
        // Queue the trees for page reclamation; purge frees them once this txn settles, and the
        // rollback path removes the entry again.
        self.queue_index_pages(txn.0, &state)?;
        self.push_undo(
            txn.0,
            UndoOp::DroppedIndex {
                index: id.0,
                state: Box::new(state),
            },
        )?;
        if parent_durable {
            self.log_op(
                &cat,
                &LoggedOp::DropIndex {
                    txn: txn.0,
                    index: id.0,
                },
            )?;
        }
        Ok(())
    }

    fn lookup_index(&self, name: &str) -> Result<Option<IndexId>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let public = (nusadb_core::PUBLIC_SCHEMA.to_owned(), name.to_owned());
        if let Some(id) = cat.idx_by_name.get(&public) {
            return Ok(Some(IndexId(*id)));
        }
        Ok(cat
            .idx_by_name
            .iter()
            .filter(|((_, n), _)| n == name)
            .map(|(_, id)| *id)
            .min()
            .map(IndexId))
    }

    fn lookup_index_in(&self, schema: &str, name: &str) -> Result<Option<IndexId>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(cat
            .idx_by_name
            .get(&(schema.to_owned(), name.to_owned()))
            .copied()
            .map(IndexId))
    }

    fn lookup_table_index(&self, table: TableId, name: &str) -> Result<Option<IndexId>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let Some(state) = cat.tables.get(&table.0) else {
            return Ok(None);
        };
        Ok(cat
            .idx_by_name
            .get(&(state.schema.schema.clone(), name.to_owned()))
            .copied()
            .filter(|id| cat.indexes.get(id).is_some_and(|i| i.def.table == table))
            .map(IndexId))
    }

    fn list_indexes(&self, table: TableId) -> Result<Vec<IndexDef>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        // In index-id order, the same on every start (see `indexes_for`).
        let mut found: Vec<(&u64, &IndexDef)> = cat
            .indexes
            .iter()
            .filter(|(_, i)| i.def.table == table)
            .map(|(id, i)| (id, &i.def))
            .collect();
        found.sort_unstable_by_key(|(id, _)| **id);
        Ok(found.into_iter().map(|(_, def)| def.clone()).collect())
    }

    fn list_indexes_as_of(&self, txn: TxnId, table: TableId) -> Result<Vec<IndexDef>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        self.indexes_for(&cat, txn, table)
    }

    fn index_is_complete(&self, index: IndexId) -> Result<bool> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(cat.indexes.get(&index.0).is_some_and(|i| i.complete))
    }

    fn index_insert(&self, txn: TxnId, index: IndexId, key: &[u8], tid: Tid) -> Result<()> {
        self.index_insert_run(txn, index, &[(key, tid)])
    }

    fn index_insert_batch(
        &self,
        txn: TxnId,
        index: IndexId,
        mut entries: Vec<(Vec<u8>, Tid)>,
    ) -> Result<()> {
        // Apply the entries in key order rather than the caller's row order. The index is a sorted
        // map keyed by these bytes, so a key-ordered batch turns the random node descents a bulk
        // load's row order would cause into sequential, cache-warm inserts. Ordering changes neither
        // the final index state nor the uniqueness outcome (two entries for one key still collide
        // once both are seen).
        if entries.is_empty() {
            return Ok(());
        }
        entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        let borrowed: Vec<(&[u8], Tid)> = entries
            .iter()
            .map(|(key, tid)| (key.as_slice(), *tid))
            .collect();
        self.index_insert_run(txn, index, &borrowed)
    }

    fn index_delete(&self, txn: TxnId, index: IndexId, key: &[u8], tid: Tid) -> Result<()> {
        self.ensure_healthy()?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        let row_id = row_id_of(tid);
        let idx = cat
            .indexes
            .get(&index.0)
            .ok_or_else(|| index_not_found(index))?;
        self.drain_open_index_scans(txn, idx.def.table)?;
        let mut data = idx.data.write().map_err(|_| poisoned())?;
        let removed = self.guarded(data.apply_delete(&self.store, key, row_id))?;
        if let Some(meta) = removed {
            self.push_undo(
                txn.0,
                UndoOp::IndexDeleted {
                    index: index.0,
                    key: key.to_vec(),
                    row_id,
                    meta,
                },
            )?;
            self.log_op(
                &cat,
                &LoggedOp::IndexDelete {
                    txn: txn.0,
                    index: index.0,
                    row_id,
                    key: key.to_vec(),
                },
            )?;
        }
        Ok(())
    }

    fn index_scan(
        &self,
        txn: TxnId,
        index: IndexId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
    ) -> Result<Box<dyn TupleScan>> {
        self.index_scan_directed(txn, index, lo, hi, ScanDirection::Forward)
    }

    fn index_scan_directed(
        &self,
        txn: TxnId,
        index: IndexId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        direction: ScanDirection,
    ) -> Result<Box<dyn TupleScan>> {
        self.index_scan_collect(txn, index, lo, hi, direction, None)
    }

    fn index_scan_directed_limited(
        &self,
        txn: TxnId,
        index: IndexId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        direction: ScanDirection,
        limit: Option<usize>,
    ) -> Result<Box<dyn TupleScan>> {
        self.index_scan_collect(txn, index, lo, hi, direction, limit)
    }

    fn index_scan_committed(
        &self,
        txn: TxnId,
        index: IndexId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
    ) -> Result<Box<dyn TupleScan>> {
        self.ensure_healthy()?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        // Latest-committed visibility (a fresh view), never the frozen snapshot: a uniqueness probe
        // must see a key another transaction committed after this one began (mirrors `scan_committed`).
        // No SERIALIZABLE read tracking — this is a system constraint probe, not a user observation.
        let view = {
            let txns = self.txns.lock().map_err(|_| poisoned())?;
            if !txns.txns.contains_key(&txn.0) {
                return Err(unknown_txn(txn));
            }
            txns.fresh_view(txn.0)
        };
        let idx = cat
            .indexes
            .get(&index.0)
            .ok_or_else(|| index_not_found(index))?;
        let table_id = idx.def.table.0;
        let t = cat
            .tables
            .get(&table_id)
            .ok_or_else(|| table_not_found(idx.def.table))?;
        // Same two-hop visibility as `index_scan` (entry stamps, then the base row), but under the
        // fresh view.
        let mut rows: Vec<(Tid, SharedTuple)> = Vec::new();
        {
            let data = idx.data.read().map_err(|_| poisoned())?;
            let undo = self.reclaim.read()?;
            let tree = ClusteredTree::open(&*self.store, t.root_id());
            if !index_range_is_empty(&lo, &hi) {
                data.scan(
                    &self.store,
                    as_slice_bound(&lo),
                    as_slice_bound(&hi),
                    false,
                    |_key, row_id, metas| {
                        if !IndexData::entry_visible(metas, &view) {
                            return Ok(true);
                        }
                        let Some((stored, overflow)) = tree.get_stored(row_id)? else {
                            return Ok(true);
                        };
                        let (meta, _) =
                            mvcc::decode_row(&stored).ok_or_else(|| corrupt_row(row_id))?;
                        let mut scratch = Vec::new();
                        let visible = match mvcc::visible_version(meta, &undo.arena, &view) {
                            Some(mvcc::Visible::Head) => {
                                head_tuple(&tree, row_id, &stored, overflow, &mut scratch)?
                            },
                            Some(mvcc::Visible::Arena(tuple)) => tuple,
                            None => return Ok(true),
                        };
                        rows.push((tid_of(row_id), SharedTuple::from(visible)));
                        Ok(true)
                    },
                )?;
            }
        }
        Ok(Box::new(VecScan {
            rows: rows.into_iter(),
        }))
    }

    fn add_unique_constraint(
        &self,
        txn: TxnId,
        table: TableId,
        name: &str,
        columns: &[String],
        primary: bool,
        nulls_not_distinct: bool,
    ) -> Result<IndexId> {
        self.ensure_healthy()?;
        // Create the backing unique index first (it takes the state latch internally). If the
        // single-PK check below rejects this, the index was created within this transaction and
        // is undone when the caller rolls back (the undo contract carried over from the predecessor engine).
        let index = self.create_index(
            txn,
            &IndexDef {
                name: name.to_owned(),
                table,
                columns: columns.to_vec(),
                key_exprs: Vec::new(),
                predicate: None,
                include: Vec::new(),
                kind: IndexKind::BTree,
                unique: true,
            },
        )?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        // At most one PRIMARY KEY per table — checked under the same guard as the insert below.
        if primary
            && cat
                .constraints
                .get(&table.0)
                .is_some_and(|cs| cs.iter().any(|c| c.primary))
        {
            return Err(Error::ConstraintViolation(format!(
                "table {} already has a primary key",
                table.0
            )));
        }
        Self::note_constraint_change(&cat, txn, table.0)?;
        cat.constraints
            .entry(table.0)
            .or_default()
            .push(UniqueState {
                name: name.to_owned(),
                columns: columns.to_vec(),
                primary,
                index: index.0,
                nulls_not_distinct,
            });
        self.push_undo(
            txn.0,
            UndoOp::AddedConstraint {
                table: table.0,
                name: name.to_owned(),
            },
        )?;
        self.log_op(
            &cat,
            &LoggedOp::AddUnique {
                txn: txn.0,
                table: table.0,
                index: index.0,
                name: name.to_owned(),
                columns: columns.to_vec(),
                primary,
                nulls_not_distinct,
            },
        )?;
        Ok(index)
    }

    fn add_check_constraint(
        &self,
        txn: TxnId,
        table: TableId,
        name: &str,
        expr: &[u8],
    ) -> Result<()> {
        self.ensure_healthy()?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        if !cat.tables.contains_key(&table.0) {
            return Err(table_not_found(table));
        }
        // A check validated against the committed rows would miss another transaction's
        // unfinished writes, which could then commit rows that violate it.
        self.lock_for_ddl(&cat, txn, table.0)?;
        if cat
            .checks
            .get(&table.0)
            .is_some_and(|cs| cs.iter().any(|c| c.name == name))
        {
            return Err(Error::ConstraintViolation(format!(
                "check constraint {name} already exists on this table"
            )));
        }
        Self::note_constraint_change(&cat, txn, table.0)?;
        cat.checks.entry(table.0).or_default().push(CheckState {
            name: name.to_owned(),
            expr: expr.to_vec(),
        });
        self.push_undo(
            txn.0,
            UndoOp::AddedCheck {
                table: table.0,
                name: name.to_owned(),
            },
        )?;
        self.log_op(
            &cat,
            &LoggedOp::AddCheck {
                txn: txn.0,
                table: table.0,
                name: name.to_owned(),
                expr: expr.to_vec(),
            },
        )?;
        Ok(())
    }

    fn drop_constraint(&self, txn: TxnId, table: TableId, name: &str) -> Result<()> {
        self.ensure_healthy()?;
        // A CHECK constraint has no backing index — handle it first.
        let backing_index = {
            let mut cat = self.catalog.write().map_err(|_| poisoned())?;
            if !self.txn_exists(txn.0)? {
                return Err(unknown_txn(txn));
            }
            self.claim_for_constraint_drop(&cat, txn, table, name)?;
            let removed_check = cat.checks.get_mut(&table.0).and_then(|list| {
                list.iter()
                    .position(|c| c.name == name)
                    .map(|p| list.remove(p))
            });
            if let Some(check) = removed_check {
                self.push_undo(
                    txn.0,
                    UndoOp::DroppedCheck {
                        table: table.0,
                        state: Box::new(check),
                    },
                )?;
                self.log_op(
                    &cat,
                    &LoggedOp::DropConstraint {
                        txn: txn.0,
                        table: table.0,
                        name: name.to_owned(),
                    },
                )?;
                return Ok(());
            }
            // A FOREIGN KEY declared on this (child) table: remove the record, then drop its
            // child-side backing index below (outside the guard — drop_index re-acquires).
            if cat
                .foreign_keys
                .get(name)
                .is_some_and(|fk| fk.child_table == table.0)
            {
                let child_index = cat.foreign_keys.get(name).and_then(|fk| fk_index(&cat, fk));
                let Some(fk) = cat.foreign_keys.remove(name) else {
                    return Err(constraint_not_found(table, name));
                };
                self.push_undo(
                    txn.0,
                    UndoOp::DroppedForeignKey {
                        state: Box::new(fk),
                    },
                )?;
                self.log_op(
                    &cat,
                    &LoggedOp::DropConstraint {
                        txn: txn.0,
                        table: table.0,
                        name: name.to_owned(),
                    },
                )?;
                child_index
            } else {
                // A UNIQUE / PRIMARY KEY backed by an index. RESTRICT: refuse if a foreign key
                // references its backing index (drop the FK first) — the safe drop order.
                let (pos, own_index) = {
                    let list = cat
                        .constraints
                        .get(&table.0)
                        .ok_or_else(|| constraint_not_found(table, name))?;
                    list.iter()
                        .enumerate()
                        .find(|(_, c)| c.name == name)
                        .map(|(i, c)| (i, key_index(&cat, table.0, c)))
                        .ok_or_else(|| constraint_not_found(table, name))?
                };
                if let Some(fk) = cat.foreign_keys.values().find(|f| {
                    f.parent_table == table.0
                        && referenced_key(&cat, f).is_some_and(|c| c.name == name)
                }) {
                    return Err(Error::ConstraintViolation(format!(
                        "cannot drop constraint {name}: foreign key {} references it (drop the foreign key first)",
                        fk.name
                    )));
                }
                let Some(list) = cat.constraints.get_mut(&table.0) else {
                    return Err(constraint_not_found(table, name));
                };
                let state = list.remove(pos);
                self.push_undo(
                    txn.0,
                    UndoOp::DroppedConstraint {
                        table: table.0,
                        state: Box::new(state),
                    },
                )?;
                self.log_op(
                    &cat,
                    &LoggedOp::DropConstraint {
                        txn: txn.0,
                        table: table.0,
                        name: name.to_owned(),
                    },
                )?;
                own_index
            }
        };
        // A database written by an earlier release may hold a constraint whose index is gone:
        // the constraint goes all the same, and an index that took its id since is not its own.
        backing_index.map_or(Ok(()), |index| {
            nusadb_core::StorageEngine::drop_index(self, txn, IndexId(index))
        })
    }

    fn list_constraints(&self, table: TableId) -> Result<Vec<Constraint>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(constraints_of(&cat, table))
    }

    fn list_constraints_as_of(&self, txn: TxnId, table: TableId) -> Result<Vec<Constraint>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        self.constraints_for(&cat, txn, table)
    }

    fn has_unique_constraint(&self, table: TableId) -> Result<bool> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(cat
            .constraints
            .get(&table.0)
            .is_some_and(|cs| !cs.is_empty()))
    }

    fn list_foreign_keys(&self, table: TableId) -> Result<Vec<ForeignKeyDef>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(foreign_keys_of(&cat, table))
    }

    fn list_foreign_keys_as_of(&self, txn: TxnId, table: TableId) -> Result<Vec<ForeignKeyDef>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        self.foreign_keys_for(&cat, txn, table)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one validate, build and record sequence under a single catalog guard per step"
    )]
    fn add_foreign_key(&self, txn: TxnId, def: &ForeignKeyDef) -> Result<IndexId> {
        self.ensure_healthy()?;
        // Validate under a brief read guard before creating the backing index.
        let parent_index = {
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            if !self.txn_exists(txn.0)? {
                return Err(unknown_txn(txn));
            }
            if !cat.tables.contains_key(&def.child_table.0) {
                return Err(table_not_found(def.child_table));
            }
            if !cat.tables.contains_key(&def.parent_table.0) {
                return Err(table_not_found(def.parent_table));
            }
            if cat.foreign_keys.contains_key(&def.name) {
                return Err(Error::ConstraintViolation(format!(
                    "foreign key {} already exists",
                    def.name
                )));
            }
            let parents = cat.constraints.get(&def.parent_table.0);
            let referenced = if def.parent_columns.is_empty() {
                // No referenced columns named ⇒ the parent's PRIMARY KEY (preferred) or, failing
                // that, any UNIQUE constraint.
                let pk = parents.and_then(|cs| cs.iter().find(|c| c.primary));
                pk.or_else(|| parents.and_then(|cs| cs.first()))
            } else {
                parents.and_then(|cs| cs.iter().find(|c| c.columns == def.parent_columns))
            };
            let Some(referenced) = referenced else {
                return Err(Error::ConstraintViolation(format!(
                    "foreign key {} references table {} which has no matching primary key or unique constraint",
                    def.name, def.parent_table.0
                )));
            };
            let parent_index = referenced.index;
            // Rows already in the child are validated against the committed parent rows, so
            // another transaction's unfinished change to the parent (a prepared delete, say) could
            // commit after and orphan one: the parent is taken exclusively too. An empty child has
            // nothing to validate, and its own exclusive lock (from its index) keeps it empty.
            if def.parent_table != def.child_table {
                let child = cat
                    .tables
                    .get(&def.child_table.0)
                    .ok_or_else(|| table_not_found(def.child_table))?;
                let mut populated = false;
                ClusteredTree::open(&*self.store, child.root_id()).scan_from_stored_with(
                    0,
                    |_, _, _| {
                        populated = true;
                        Ok(false)
                    },
                )?;
                if populated {
                    self.lock_for_ddl(&cat, txn, def.parent_table.0)?;
                }
            }
            parent_index
        };
        // The child-side (non-unique) index over the FK columns (re-acquires internally).
        let child_index = self.create_index(
            txn,
            &IndexDef {
                name: def.name.clone(),
                table: def.child_table,
                columns: def.child_columns.clone(),
                key_exprs: Vec::new(),
                predicate: None,
                include: Vec::new(),
                kind: IndexKind::BTree,
                unique: false,
            },
        )?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        Self::note_foreign_key_added(&cat, txn, def)?;
        cat.foreign_keys.insert(
            def.name.clone(),
            FkState {
                name: def.name.clone(),
                child_table: def.child_table.0,
                child_columns: def.child_columns.clone(),
                parent_table: def.parent_table.0,
                parent_index,
                child_index: child_index.0,
                on_delete: def.on_delete,
                on_update: def.on_update,
            },
        );
        self.push_undo(
            txn.0,
            UndoOp::AddedForeignKey {
                name: def.name.clone(),
                child_table: def.child_table.0,
            },
        )?;
        self.log_op(
            &cat,
            &LoggedOp::AddFk {
                txn: txn.0,
                name: def.name.clone(),
                child_table: def.child_table.0,
                child_columns: def.child_columns.clone(),
                parent_table: def.parent_table.0,
                parent_index,
                child_index: child_index.0,
                on_delete: def.on_delete,
                on_update: def.on_update,
            },
        )?;
        Ok(child_index)
    }

    fn fk_check(&self, txn: TxnId, name: &str, key: &[u8]) -> Result<()> {
        self.ensure_healthy()?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let view = {
            let txns = self.txns.lock().map_err(|_| poisoned())?;
            if !txns.txns.contains_key(&txn.0) {
                return Err(unknown_txn(txn));
            }
            txns.view_for(txn.0)?
        };
        let fk = cat
            .foreign_keys
            .get(name)
            .ok_or_else(|| fk_not_found(name))?;
        let exists = !self
            .visible_rows_for_index_key(&cat, &view, fk.parent_index, fk.parent_table, key)?
            .is_empty();
        if exists {
            Ok(())
        } else {
            Err(Error::ConstraintViolation(format!(
                "foreign key {name}: referenced key not present in parent"
            )))
        }
    }

    fn fk_on_delete(&self, txn: TxnId, parent_table: TableId, parent_key: &[u8]) -> Result<u64> {
        self.ensure_healthy()?;
        // Under the read guard: gather the dependent child rows per FK referencing this parent.
        let mut cascade: Vec<(u64, u64)> = Vec::new();
        {
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            let view = {
                let txns = self.txns.lock().map_err(|_| poisoned())?;
                if !txns.txns.contains_key(&txn.0) {
                    return Err(unknown_txn(txn));
                }
                txns.view_for(txn.0)?
            };
            for fk in cat
                .foreign_keys
                .values()
                .filter(|f| f.parent_table == parent_table.0)
            {
                let children = self.visible_rows_for_index_key(
                    &cat,
                    &view,
                    fk.child_index,
                    fk.child_table,
                    parent_key,
                )?;
                if children.is_empty() {
                    continue;
                }
                match fk.on_delete {
                    FkAction::Cascade => {
                        for row_id in children {
                            cascade.push((fk.child_table, row_id));
                        }
                    },
                    FkAction::Restrict | FkAction::NoAction => {
                        return Err(Error::ConstraintViolation(format!(
                            "foreign key {}: {} dependent row(s) remain on the referenced row",
                            fk.name,
                            children.len()
                        )));
                    },
                    FkAction::SetNull | FkAction::SetDefault => {
                        return Err(Error::ConstraintViolation(format!(
                            "foreign key {}: SET NULL/SET DEFAULT requires a SQL-layer row rewrite",
                            fk.name
                        )));
                    },
                }
            }
        }
        // Delete the cascaded children outside the guard (delete re-acquires).
        let count = u64::try_from(cascade.len()).unwrap_or(u64::MAX);
        for (child_table, row_id) in cascade {
            self.delete(txn, TableId(child_table), tid_of(row_id))?;
        }
        Ok(count)
    }

    fn analyze_table(&self, txn: TxnId, table: TableId, stats: &TableStats) -> Result<()> {
        self.ensure_healthy()?;
        let mut cat = self.catalog.write().map_err(|_| poisoned())?;
        if !self.txn_exists(txn.0)? {
            return Err(unknown_txn(txn));
        }
        if !cat.tables.contains_key(&table.0) {
            return Err(table_not_found(table));
        }
        let previous = cat.stats.insert(table.0, stats.clone());
        // Statistics are now fresh: clear the auto-analyze churn tally for this table. (If this
        // transaction later rolls back the stats revert via the undo op below; the churn reset is a
        // benign hint that simply re-accumulates — it never affects correctness.)
        if let Some(state) = cat.tables.get(&table.0) {
            state.reset_churn();
        }
        self.push_undo(
            txn.0,
            UndoOp::AnalyzedTable {
                table: table.0,
                previous: previous.map(Box::new),
            },
        )?;
        self.log_op(
            &cat,
            &LoggedOp::SetStats {
                txn: txn.0,
                table: table.0,
                stats: stats.clone(),
            },
        )?;
        Ok(())
    }

    fn schema_for_version(&self, table: TableId, version: u32) -> Result<Option<TableSchema>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(cat
            .tables
            .get(&table.0)
            .and_then(|t| t.schema_history.get(&version).cloned()))
    }

    fn current_schema_version(&self, table: TableId) -> Result<Option<u32>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(cat.tables.get(&table.0).map(|t| t.schema_version))
    }

    fn table_stats(&self, table: TableId) -> Result<Option<TableStats>> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(cat.stats.get(&table.0).cloned())
    }

    fn row_count(&self, table: TableId) -> Result<u64> {
        self.ensure_healthy()?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let t = cat
            .tables
            .get(&table.0)
            .ok_or_else(|| table_not_found(table))?;
        // Live + committed: the newest version is undeleted and its creator has ended (an ended
        // transaction present in the tree is committed — rollback erases physically). The active
        // set is snapshotted once: a transaction that ends mid-scan flips rows from "not counted"
        // to "counted" either way, the same race a single-latch count had against a commit
        // waiting on the latch.
        let active = {
            let txns = self.txns.lock().map_err(|_| poisoned())?;
            txns.active.clone()
        };
        let tree = ClusteredTree::open(&*self.store, t.root_id());
        let mut count: u64 = 0;
        // Headers only: a chained row's chain is never touched, so this needs no reclamation gate.
        tree.scan_stored_with(|row_id, stored, _| {
            let (meta, _) = mvcc::decode_row(stored).ok_or_else(|| corrupt_row(row_id))?;
            if meta.xmax == mvcc::NO_XMAX && !active.contains(&meta.xmin) {
                count += 1;
            }
            Ok(())
        })?;
        Ok(count)
    }

    fn approx_row_count(&self, table: TableId) -> Result<u64> {
        // Fast path: an initialized counter is a single atomic load under the shared catalog guard.
        let cached = {
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            let Some(t) = cat.tables.get(&table.0) else {
                // A table another transaction is dropping still resolves for everyone else, so
                // their planners ask for its size; any read of it is refused when it runs.
                if self.dropped_by_running(&cat, table)? {
                    return Ok(0);
                }
                return Err(table_not_found(table));
            };
            t.approx_rows_raw()
        };
        if cached != TableState::APPROX_UNINIT {
            return Ok(cached);
        }
        // First access (or post-restart, where the in-memory counter is 0 but the tree holds rows):
        // fill it from an O(n) walk. `row_count` takes its own catalog guard, so ours must be
        // released first (a std `RwLock` read is not reliably re-entrant). A commit that lands
        // between the walk and the store skips the still-uninitialized counter, and `init_approx_rows`
        // only fills if still `UNINIT`, so the estimate is at worst off by the writes committed during
        // the walk — a bounded, one-time approximation, fine for a routing hint.
        let counted = self.row_count(table)?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let t = cat
            .tables
            .get(&table.0)
            .ok_or_else(|| table_not_found(table))?;
        t.init_approx_rows(counted);
        Ok(t.approx_rows_raw())
    }

    fn churn_since_analyze(&self, table: TableId) -> Result<u64> {
        // A single atomic load under the shared catalog guard; `0` for an unknown or freshly-analysed
        // table. Maintained per commit ([`TableState::add_churn`]) and reset by `analyze_table`.
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        Ok(cat.tables.get(&table.0).map_or(0, TableState::churn_raw))
    }
}

#[allow(
    clippy::significant_drop_tightening,
    reason = "each sharded guard IS the critical section of its domain: dropping it earlier \
              than its last use would race the very invariant it guards (see the latching \
              discipline on the struct docs)"
)]
impl BtreeEngine {
    /// Shared body of the directed index scan (both the plain and the `LIMIT`-capped forms). Walks
    /// the index's ordered key range in `direction`, resolving each entry to its visible base row,
    /// and — when `limit` is given — stops after that many visible rows, so an `ORDER BY … LIMIT`
    /// served from the index does `O(limit)` work instead of `O(range)`. Under `SERIALIZABLE` the
    /// key range the walk covered is recorded (up to the key it stopped at under a cap), the
    /// narrower read set an index `LIMIT` scan produces.
    fn index_scan_collect(
        &self,
        txn: TxnId,
        index: IndexId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        direction: ScanDirection,
        limit: Option<usize>,
    ) -> Result<Box<dyn TupleScan>> {
        self.ensure_healthy()?;
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let idx = cat
            .indexes
            .get(&index.0)
            .ok_or_else(|| index_not_found(index))?;
        let table_id = idx.def.table.0;
        self.check_read_snapshot(&cat, txn, table_id)?;
        let t = cat
            .tables
            .get(&table_id)
            .ok_or_else(|| table_not_found(idx.def.table))?;
        let (view, serializable, registration) = {
            let mut txns = self.txns.lock().map_err(|_| poisoned())?;
            let level = txns
                .txns
                .get(&txn.0)
                .map(|t| t.level)
                .ok_or_else(|| unknown_txn(txn))?;
            let view = txns.view_for(txn.0)?;
            let serializable = matches!(level, IsolationLevel::Serializable);
            // What a SERIALIZABLE scan reads (`TxnState::index_reads`): an uncapped one covers
            // `[lo, hi]` whatever it finds, recorded here under the lock already held.
            if let (true, None, Some(state)) = (serializable, limit, txns.txns.get_mut(&txn.0)) {
                let read =
                    IndexRangeRead::covered(index.0, lo.clone(), hi.clone(), None, direction);
                state.record_index_read(table_id, read);
            }
            // A forward scan of a whole range streams, like a table scan: its view is pinned
            // with purge before `txns` is released and it walks the index a batch at a time. A
            // capped or backward scan reads only what its `ORDER BY ... LIMIT` needs, and a
            // SERIALIZABLE one records its read set, so those still read at open.
            let registration = if serializable
                || limit.is_some()
                || direction == ScanDirection::Backward
                || index_range_is_empty(&lo, &hi)
                || matches!((&lo, &hi), (Bound::Included(l), Bound::Included(h)) if l == h)
            {
                None
            } else {
                let range = IndexRange {
                    data: Arc::clone(&idx.data),
                    lo: lo.clone(),
                    hi: hi.clone(),
                    resume: None,
                };
                Some(self.register_index_stream(txn, &view, t.root_id(), table_id, range)?)
            };
            (view, serializable, registration)
        };
        if let Some((key, state)) = registration {
            return Ok(Box::new(StreamScan {
                state,
                views: Arc::clone(&self.scan_views),
                key,
            }));
        }
        // Ordered key walk over `[lo, hi]` — ascending for a forward scan, descending (the same rows
        // reversed) for a backward one. Two visibility hops per entry: the ENTRY's own
        // stamps first — the row keeps its address across versions, so only the stamps can tell
        // this reader whether its visible version carries this key (an `UPDATE` that moved the
        // row dead-stamps the old key's entry and its new key's entry is unseen by older
        // snapshots) — then the base row under the caller's view (a rolled-back or deleted row
        // resolves to nothing). Entry iteration holds the index read latch; the base-row hop is
        // a latch-free tree read under the reclamation gate.
        let mut rows: Vec<(Tid, SharedTuple)> = Vec::new();
        // The key of the last row a capped scan returned, where it stopped.
        let mut stopped_at: Option<Vec<u8>> = None;
        {
            let data = idx.data.read().map_err(|_| poisoned())?;
            let undo = self.reclaim.read()?;
            let tree = ClusteredTree::open(&*self.store, t.root_id());
            // A range that can hold no key is answered empty rather than walked. Each entry
            // is resolved to its row as the walk goes; returning `false` stops it (a `LIMIT`-capped
            // ordered scan needs only the first `limit` visible rows in key order).
            let mut visit = |key: &[u8], row_id: u64, metas: &[EntryMeta]| -> Result<bool> {
                if !IndexData::entry_visible(metas, &view) {
                    return Ok(true);
                }
                let Some((stored, overflow)) = tree.get_stored(row_id)? else {
                    return Ok(true);
                };
                let (meta, _) = mvcc::decode_row(&stored).ok_or_else(|| corrupt_row(row_id))?;
                let mut scratch = Vec::new();
                let visible = match mvcc::visible_version(meta, &undo.arena, &view) {
                    Some(mvcc::Visible::Head) => {
                        head_tuple(&tree, row_id, &stored, overflow, &mut scratch)?
                    },
                    Some(mvcc::Visible::Arena(tuple)) => tuple,
                    None => return Ok(true),
                };
                rows.push((tid_of(row_id), SharedTuple::from(visible)));
                if limit.is_none_or(|cap| rows.len() < cap) {
                    Ok(true)
                } else {
                    if serializable {
                        stopped_at = Some(key.to_vec());
                    }
                    Ok(false)
                }
            };
            if !index_range_is_empty(&lo, &hi) {
                data.walk_rows(
                    &self.store,
                    as_slice_bound(&lo),
                    as_slice_bound(&hi),
                    direction == ScanDirection::Backward,
                    &mut visit,
                )?;
            }
        }
        // A capped SERIALIZABLE scan covered the range up to the key it stopped at: a key added
        // before that point would have changed what the `LIMIT` returned, one past it would not.
        if serializable && limit.is_some() {
            let read = IndexRangeRead::covered(index.0, lo, hi, stopped_at, direction);
            self.record_index_read(txn, table_id, read)?;
        }
        Ok(Box::new(VecScan {
            rows: rows.into_iter(),
        }))
    }

    /// [`TxnState::record_index_read`] for `txn`, under the transaction table's lock.
    fn record_index_read(&self, txn: TxnId, table: u64, range: IndexRangeRead) -> Result<()> {
        if let Some(state) = self
            .txns
            .lock()
            .map_err(|_| poisoned())?
            .txns
            .get_mut(&txn.0)
        {
            state.record_index_read(table, range);
        }
        Ok(())
    }

    /// [`TxnDomain::lock_table_for_ddl`] for `txn` on `table`, named for its message from `cat`.
    fn lock_for_ddl(&self, cat: &Catalog, txn: TxnId, table: u64) -> Result<()> {
        let label = table_label(cat, table);
        self.txns
            .lock()
            .map_err(|_| poisoned())?
            .lock_table_for_ddl(txn.0, table, &label)
    }

    /// Whether `txn` is a known (begun, not yet ended) transaction — the guard every mutating
    /// call runs first.
    fn txn_exists(&self, txn: u64) -> Result<bool> {
        Ok(self
            .txns
            .lock()
            .map_err(|_| poisoned())?
            .txns
            .contains_key(&txn))
    }

    /// Record the inverse of an applied write on `txn`'s undo list (rank 6, O(1) critical
    /// section). Tolerates an unknown transaction exactly like the old in-latch
    /// `if let Some(t) = txns.get_mut(..)` did.
    fn push_undo(&self, txn: u64, op: UndoOp) -> Result<()> {
        self.ensure_healthy()?;
        if let Some(t) = self.txns.lock().map_err(|_| poisoned())?.txns.get_mut(&txn) {
            match op {
                UndoOp::CreatedTable { table } => {
                    t.created_tables.insert(table);
                },
                UndoOp::DroppedTable { table, .. } => {
                    t.dropped_tables.insert(table, t.undo.len());
                },
                _ => {},
            }
            t.undo.push(op);
        }
        Ok(())
    }

    /// Record the inverses of a run of applied writes on `txn`'s undo list, in order, under one
    /// acquisition of the transaction lock: the entries a loop of [`push_undo`](Self::push_undo)
    /// calls leaves, for one lock round trip instead of one per write.
    fn push_undo_run(&self, txn: u64, ops: UndoLog) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        self.ensure_healthy()?;
        if let Some(t) = self.txns.lock().map_err(|_| poisoned())?.txns.get_mut(&txn) {
            t.undo.append(ops);
        }
        Ok(())
    }

    /// Insert index entries for `txn`: the uniqueness check, the apply, the undo entry and the log
    /// record of each, in order. `index_insert` is a run of one and `index_insert_batch` a run of
    /// the whole sorted batch.
    ///
    /// The entries go in runs of [`INDEX_INSERT_RUN`]. Each run looks the index up under the
    /// catalog read guard, takes the index write latch, and lets the catalog go before it applies
    /// anything, so a catalog writer (DDL, `ANALYZE`, a schema change) waits for at most the
    /// lookup, never for the run, and a large batch cannot hold DDL or other sessions off. The
    /// latch is held from the run's first check to its last log record (so the uniqueness decision
    /// and the mutation stay one atomic step, and same-index log order equals apply order), and
    /// the run pushes its undo entries under one transaction lock and appends its log records under
    /// one log lock, where the per-entry path took the transaction lock twice and the log lock
    /// once per entry.
    ///
    /// Without the catalog, a concurrent `DROP INDEX` (or the rollback that removes a new index)
    /// still cannot slip into a run: it takes the index latch before it queues the trees for
    /// reclamation and logs the drop, so it waits for the run, and its record follows the run's
    /// records. The next run then finds the index gone, or a different instance under the same id,
    /// and fails as the next single insert would have. A uniqueness check that has to read the
    /// table (the key already has an alive entry for another row) is the one step that needs the
    /// catalog while the latch is held, so the run ends before such an entry and that entry goes
    /// alone with both held, as the per-entry path did.
    ///
    /// An entry that fails ends the call after the entries before it are recorded with their undo
    /// entries and log records, exactly the state the loop of single inserts left, and rollback
    /// removes them with the transaction.
    fn index_insert_run(&self, txn: TxnId, index: IndexId, entries: &[(&[u8], Tid)]) -> Result<()> {
        self.ensure_healthy()?;
        let mut instance: Option<Arc<RwLock<IndexData>>> = None;
        let mut rest = entries;
        let mut needs_catalog = false;
        while !rest.is_empty() {
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            if !self.txn_exists(txn.0)? {
                return Err(unknown_txn(txn));
            }
            let idx = cat
                .indexes
                .get(&index.0)
                .filter(|i| instance.as_ref().is_none_or(|d| Arc::ptr_eq(d, &i.data)))
                .ok_or_else(|| index_not_found(index))?;
            let table = idx.def.table;
            if instance.is_none() {
                self.drain_open_index_scans(txn, table)?;
                instance = Some(Arc::clone(&idx.data));
            }
            let check_unique = checks_uniqueness(&cat, index.0, &idx.def);
            let name = if check_unique {
                idx.def.name.clone()
            } else {
                String::new()
            };
            let durable = cat.index_is_durable(index.0);
            let latch = Arc::clone(&idx.data);
            // Taken under the catalog guard (catalog before index latch, the rank order), so the
            // instance just checked is the one the run writes.
            let mut data = latch.write().map_err(|_| poisoned())?;
            let (held, limit) = if needs_catalog {
                (Some(cat), 1)
            } else {
                drop(cat);
                (None, INDEX_INSERT_RUN.min(rest.len()))
            };
            needs_catalog = false;
            let mut undo = UndoLog::for_run(limit);
            let mut records = Vec::with_capacity(if durable { limit } else { 0 });
            let mut applied = Ok(());
            let mut done = 0;
            for &(key, tid) in rest.iter().take(limit) {
                let row_id = row_id_of(tid);
                // Uniqueness: reject if `key` already maps to a *live* (newest version not
                // deleted) row other than `tid`. Stale entries (rolled-back / deleted / superseded
                // rows) don't count, so an UPDATE that re-inserts the same key after deleting the
                // old entry is fine.
                if check_unique {
                    match unique_candidates(&self.store, &data, key, row_id) {
                        Ok(others) if others.is_empty() => {},
                        Ok(others) => {
                            let Some(cat) = held.as_ref() else {
                                needs_catalog = true;
                                break;
                            };
                            if let Err(e) = self.check_rows_alive(cat, table, &name, &others) {
                                applied = Err(e);
                                break;
                            }
                        },
                        Err(e) => {
                            applied = Err(e);
                            break;
                        },
                    }
                }
                let owned = key.to_vec();
                match self.guarded(data.apply_insert(&self.store, &owned, row_id, txn.0)) {
                    // A same-key re-insert (an UPDATE that did not move the key) changed nothing,
                    // so nothing may be undone: rollback would strip the committed entry.
                    Ok(AppliedInsert::Inserted { stamped }) => undo.push(UndoOp::IndexInserted {
                        index: index.0,
                        key: owned.clone(),
                        row_id,
                        stamped,
                    }),
                    Ok(_) => {},
                    Err(e) => {
                        applied = Err(e);
                        break;
                    },
                }
                if durable {
                    records.push(
                        LoggedOp::IndexInsert {
                            txn: txn.0,
                            index: index.0,
                            row_id,
                            key: owned,
                        }
                        .to_record(),
                    );
                }
                done += 1;
            }
            // What was applied is recorded before the latch goes, failure or not: undo first, so
            // a failed log append leaves the transaction able to roll the entries back.
            let recorded = self
                .push_undo_run(txn.0, undo)
                .and_then(|()| self.log_records(&records));
            drop(data);
            drop(held);
            applied?;
            recorded?;
            rest = rest.get(done..).unwrap_or_default();
        }
        Ok(())
    }

    /// Fail if one of `others` (rows a unique index maps the new key to) is alive: its newest
    /// version is not deleted. Called with the catalog guard and the index write latch held.
    fn check_rows_alive(
        &self,
        cat: &Catalog,
        table: TableId,
        name: &str,
        others: &[u64],
    ) -> Result<()> {
        let Some(t) = cat.tables.get(&table.0) else {
            return Ok(());
        };
        let tree = ClusteredTree::open(&*self.store, t.root_id());
        for &other in others {
            if let Some((stored, _)) = tree.get_stored(other)? {
                let (meta, _) = mvcc::decode_row(&stored).ok_or_else(|| corrupt_row(other))?;
                if meta.xmax == mvcc::NO_XMAX {
                    return Err(Error::ConstraintViolation(format!(
                        "duplicate key violates unique index {name}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Charge `bytes` of uncommitted row memory to `txn` against the optional per-transaction
    /// ceiling, **before** the write mutates anything — so a rejection leaves no partial state and
    /// the transaction aborts through the ordinary undo path. `None` limit (the default) charges
    /// and never rejects. An unknown `txn` is tolerated (the caller's own existence check reports
    /// it); the running total is discarded when the transaction ends.
    fn charge_txn_memory(&self, txn: u64, bytes: u64) -> Result<()> {
        // No limit configured (the default): charge nothing and, crucially, take no lock — so the
        // common bulk-write path keeps its exact prior cost (one `txns` acquisition per row, not two).
        let Some(limit) = self.max_txn_write_bytes else {
            return Ok(());
        };
        let mut guard = self.txns.lock().map_err(|_| poisoned())?;
        if let Some(t) = guard.txns.get_mut(&txn) {
            let next = t.write_bytes.saturating_add(bytes);
            if next > limit {
                return Err(txn_memory_exceeded(limit, next));
            }
            t.write_bytes = next;
        }
        Ok(())
    }

    /// Reject a row `insert` or `update` when what cannot be evicted has grown to the configured
    /// ceiling, **before** the write mutates anything, so a rejection leaves no partial state and
    /// the transaction aborts through the ordinary undo path. The page store itself never refuses
    /// (a split must never stop half way), which is why the refusal lives at this boundary. `None`
    /// limit (the default) never rejects. The footprint is pages changed since the last
    /// checkpoint that cannot spill plus the in-memory indexes
    /// ([`pinned_bytes`](Self::pinned_bytes)); clean pages do not count, since the cache evicts
    /// them. A `CREATE INDEX`, which builds through `index_insert`, is not
    /// gated and keeps its prior behavior.
    fn check_resident_memory(&self, incoming: u64) -> Result<()> {
        let Some(limit) = self.max_total_resident_bytes else {
            return Ok(());
        };
        let resident = self.pinned_bytes()?;
        // The incoming bytes count too: a row that spills into an overflow chain can be
        // megabytes, and admitting it on the footprint before it lands would overshoot by that.
        if resident >= limit || resident.saturating_add(incoming) > limit {
            return Err(resident_memory_exceeded(
                limit,
                resident,
                !self.store.can_spill(),
            ));
        }
        Ok(())
    }

    /// Whether undoing `ops` mutates the catalog maps (DDL-shaped inverses) — those need the
    /// catalog write guard; row/index inverses run under `read` (the per-object latches do the
    /// real exclusion).
    fn undo_needs_catalog_write(ops: &UndoLog) -> bool {
        ops.iter().any(|op| {
            !matches!(
                op,
                UndoOp::Inserted { .. }
                    | UndoOp::Updated { .. }
                    | UndoOp::Deleted { .. }
                    | UndoOp::IndexInserted { .. }
                    | UndoOp::IndexDeleted { .. }
                    | UndoOp::CreatedSequence { .. }
                    | UndoOp::DroppedSequence { .. }
            )
        })
    }

    /// Apply the in-memory inverses of `ops` under ONE catalog guard — and, iff `compensate`
    /// (the savepoint path: the transaction may still commit, so replay needs logical inverses),
    /// append the compensation records under that same guard, so replay's view of
    /// catalog-shaped inverses can never interleave with a concurrent DDL. A full abort passes
    /// `false`: replay excludes an uncommitted transaction wholesale, no compensation needed.
    ///
    /// # Errors
    /// Propagates WAL append/fsync and page-store failures.
    fn rollback_tail(&self, txn: TxnId, ops: UndoLog, compensate: bool) -> Result<()> {
        // The ops have already left the transaction's undo list: whatever stops this part way
        // (a compensation that cannot be logged, an undo that cannot be applied) leaves memory
        // disagreeing with the log, so it stops the engine.
        let undone = self.apply_rollback_tail(txn, ops, compensate);
        self.guarded(undone)
    }

    fn apply_rollback_tail(&self, txn: TxnId, ops: UndoLog, compensate: bool) -> Result<()> {
        if Self::undo_needs_catalog_write(&ops) {
            let mut cat = self.catalog.write().map_err(|_| poisoned())?;
            if compensate {
                self.log_compensations(&cat, txn, &ops)?;
            }
            self.undo_ops(&mut CatalogRef::Write(&mut cat), txn.0, ops)
        } else {
            let cat = self.catalog.read().map_err(|_| poisoned())?;
            if compensate {
                self.log_compensations(&cat, txn, &ops)?;
            }
            self.undo_ops(&mut CatalogRef::Read(&cat), txn.0, ops)
        }
    }

    /// Take `txn`'s state out of the transaction table, for an abort of a failed commit.
    fn take_txn(&self, txn: TxnId) -> Result<TxnState> {
        let mut t = self.txns.lock().map_err(|_| poisoned())?;
        t.txns.remove(&txn.0).ok_or_else(|| unknown_txn(txn))
    }

    /// Undo `txn`'s applied writes, release its locks, and neutralize any non-transactional side
    /// effect it logged — the shared body of `rollback` and the `SERIALIZABLE` commit-time abort,
    /// so the two can never drift. The caller has removed `txn` from the txn map (no further ops
    /// can join) but **left it in `active`**: a [`ReadView`] equates "ended and present" with
    /// committed, so the transaction may only leave `active` — here, last — once every one of
    /// its versions is physically gone. Locks release last too, so a constraint path guarded by
    /// a key lock never observes a mid-undo index state.
    ///
    /// Always ends the transaction: an undo that fails stops the engine instead (see
    /// [`fail_stop`](Self::fail_stop)), and the durable bookkeeping afterwards is best-effort.
    fn abort(&self, txn: TxnId, state: TxnState) {
        self.abort_with(txn, state, true);
    }

    /// [`abort`](Self::abort), with the advisory `AbortTxn` marker left out when the caller has
    /// already made one durable (`ROLLBACK PREPARED`).
    fn abort_with(&self, txn: TxnId, state: TxnState, log_marker: bool) {
        let locks = state.locks;
        let undo = state.undo;
        // Capture which sequences need a durable `SeqDrop` compensation before `undo` is consumed.
        let created_sequences: Vec<u64> = undo
            .iter()
            .filter_map(|op| match op {
                UndoOp::CreatedSequence { id, .. } => Some(*id),
                _ => None,
            })
            .collect();

        // 1. Physically erase this transaction's versions FIRST, before any fallible log append,
        //    so a full disk can never strand the undo half-done. The undo writes no log of its
        //    own; it can still fail on a page that cannot be read (from the image or the spill)
        //    or on a poisoned lock. `rollback_tail` then stops the engine: it serves nothing more
        //    until a restart rebuilds it from the log, while the teardown below still runs so the
        //    transaction does not stay stranded with its locks.
        //    An engine already stopped leaves memory as it is: the restart rebuilds it anyway.
        if !self.faulted.load(Ordering::Acquire) {
            let _ = self.rollback_tail(txn, undo, false);
        }

        // 2. Versions are gone, so the transaction may now safely leave `active` and drop its locks.
        //    Do this BEFORE the advisory WAL append so a failed append (e.g. ENOSPC) can never
        //    strand the transaction in `active` with its locks held forever.
        let Ok(mut t) = self.txns.lock() else {
            // The undo already erased every version, but a poisoned lock blocks removing the
            // transaction from `active` and releasing its locks — it would stay stranded forever
            // (purge pinned, locks held). A poisoned lock is an undefined-state situation; stop so
            // recovery rebuilds clean, leak-free state on restart.
            eprintln!(
                "nusadb-btree: FATAL: txns lock poisoned during abort teardown; aborting so \
                 recovery rebuilds a clean state on restart"
            );
            std::process::abort();
        };
        t.active.remove(&txn.0);
        if t.admission_paused > 0 {
            self.txn_ended.notify_all();
        }
        t.release_locks(txn.0, &locks);

        // 3. Best-effort durable bookkeeping — MUST NOT abort the process on failure, or a full disk
        //    would take the whole server down in an ENOSPC crash-loop (the disk is still full on
        //    restart). The `AbortTxn` marker is purely advisory: recovery already excludes any
        //    transaction without a `CommitTxn`, so a missing marker changes nothing. The `SeqDrop`
        //    compensation neutralizes a rolled-back non-transactional CREATE SEQUENCE; if it cannot
        //    be logged, that sequence may resurrect on recovery — a rare, benign anomaly we accept
        //    over killing every connection. The disk-full error surfaces to the client that hit it;
        //    the server keeps serving every other connection.
        // A standby logs nothing of its own: nothing of this transaction reached the log (its
        // writes were refused at their log step, and the in-memory ones are undone above), so
        // there is nothing a marker would exclude.
        if self.is_standby() {
            return;
        }
        if log_marker && let Err(e) = self.log(&WalRecord::AbortTxn { txn }) {
            eprintln!("nusadb-btree: WARN: could not log advisory AbortTxn for {txn:?}: {e}");
        }
        for id in created_sequences {
            if let Err(e) = self.log_durable(&LoggedOp::SeqDrop { txn: 0, id }.to_record()) {
                eprintln!(
                    "nusadb-btree: WARN: could not log SeqDrop compensation for sequence {id}: {e}"
                );
            }
        }
    }

    /// Whether a `SERIALIZABLE` transaction has a read-write antidependency that makes its
    /// schedule non-serializable: a row it read has, since its
    /// snapshot, been created or deleted by a **concurrent transaction that has committed** (one
    /// its `BEGIN` snapshot cannot see and that is no longer active). Row-level detection — it
    /// prevents write-skew over existing rows (the Hermitage `G2` anomaly); predicate/phantom
    /// antidependencies over not-yet-existing rows are the further, predicate-level SSI refinement this engine
    /// owns. A no-op for every other isolation level: `REPEATABLE READ` is snapshot isolation and
    /// permits write-skew by design.
    ///
    /// # Errors
    /// Propagates page-store I/O and corruption-class decode failures.
    ///
    /// Runs under the commit gate. The txn domain is only SNAPSHOTTED (read set, pinned view,
    /// active/staged sets) — its lock is NOT held across the tree walk, so other workers keep
    /// running ops while a big read set is checked. The snapshot is sound because [check →
    /// stage] is serialized by the gate: a committer that staged before this check is in the
    /// staged snapshot (conflicting), and one that stages later runs its own check behind this
    /// gate hold and sees THIS transaction instead. A writer that begins or aborts mid-walk can
    /// only push the verdict toward a spurious conservative abort (the caller retries) — never
    /// toward missing a real conflict. The chain walk holds the reclamation gate so no slot it
    /// can reach is recycled under it.
    fn serializable_read_conflict(&self, txn: u64) -> Result<bool> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        let (reads, mut predicate_reads, index_reads, pinned, active, staged) = {
            let txns = self.txns.lock().map_err(|_| poisoned())?;
            let Some(state) = txns.txns.get(&txn) else {
                return Ok(false);
            };
            if !matches!(state.level, IsolationLevel::Serializable)
                || (state.reads.is_empty()
                    && state.predicate_reads.is_empty()
                    && state.index_reads.is_empty())
            {
                return Ok(false);
            }
            if txns.read_table_dropped(&cat, txn, state) {
                return Ok(true);
            }
            // SSI narrowing: a table whose write version has not moved since this
            // transaction began provably had no concurrent committer (or stager) write a row
            // in it — no stamp in it can conflict, so every read of it skips validation. The
            // read-mostly workload validates nothing; the check degrades gracefully to the
            // full per-row walk only for tables that were actually written concurrently. Applied to
            // both the row read set and the full-scan predicate set.
            let write_moved = |table: u64| {
                // Skip only when the STAGED-instant version equals the FINISHED-instant
                // version this reader saw at begin: any writer staged since — including
                // one still mid-fsync, whose rows the reader could not see — breaks the
                // equality and forces full validation.
                let staged_now = txns
                    .table_write_versions_staged
                    .get(&table)
                    .copied()
                    .unwrap_or(0);
                let finished_at_begin = state
                    .write_versions_at_begin
                    .get(&table)
                    .copied()
                    .unwrap_or(0);
                staged_now != finished_at_begin
            };
            let reads: Vec<(u64, u64)> = state
                .reads
                .iter()
                .copied()
                .filter(|&(table, _)| write_moved(table))
                .collect();
            let predicate_reads: Vec<u64> = state
                .predicate_reads
                .iter()
                .copied()
                .filter(|&table| write_moved(table))
                .collect();
            let index_reads = state.index_range_checks(&write_moved);
            if reads.is_empty() && predicate_reads.is_empty() && index_reads.is_empty() {
                return Ok(false);
            }
            // A prepared transaction will commit unless someone rolls it back, so it counts as
            // committed here, like a staged one (an abort it then sees was merely conservative).
            let mut staged = txns.staged.clone();
            staged.extend(txns.prepared_gids.values().copied());
            // Judged by the snapshot the reads were made under (see `TxnState::snapshot`).
            (
                reads,
                predicate_reads,
                index_reads,
                state.snapshot().clone(),
                txns.active.clone(),
                staged,
            )
        };
        // A stamp is a conflicting write iff a concurrent transaction (unseen by this one's begin
        // snapshot) made it AND has already committed (is no longer active). An unseen-but-active
        // writer is not itself a conflict — first-committer-wins, checked when it commits — but it
        // must NOT hide a committed writer beneath it: the check walks the version chain from the
        // newest version down to the one this transaction's snapshot saw, so an in-flight write
        // stacked on top of a concurrent-committed write is still caught.
        // A stamp conflicts iff its transaction is committed — or STAGED: a staged commit's
        // marker is already appended, ordering it ahead of this transaction's in the log, so it
        // must count as committed here even though its group fsync has not returned yet (if that
        // fsync ultimately fails, this abort was merely conservative).
        let conflicting = |stamp: u64| {
            stamp != txn
                && !pinned.sees(stamp)
                && (!active.contains(&stamp) || staged.contains(&stamp))
        };
        if self.index_range_conflict(
            &cat,
            &index_reads,
            &pinned,
            &conflicting,
            &mut predicate_reads,
        )? {
            return Ok(true);
        }
        let undo = self.reclaim.read()?;
        for &(table, row_id) in &reads {
            let Some(t) = cat.tables.get(&table) else {
                continue; // the table was dropped; nothing left to conflict on
            };
            let tree = ClusteredTree::open(&*self.store, t.root_id());
            let Some((stored, _)) = tree.get_stored(row_id)? else {
                continue;
            };
            if chain_conflicts(&undo, &pinned, &conflicting, row_id, &stored)? {
                return Ok(true);
            }
        }
        // A table read in full: any row a concurrent-committed transaction created, changed or
        // deleted conflicts. A new row is a phantom that would have fallen inside the scan's
        // whole-relation predicate; a changed or deleted one is a row the scan saw (or that an
        // index read recorded as the whole table stood for). Each chain is walked like a row read,
        // so a committed write under an in-flight one is still found.
        for &table in &predicate_reads {
            let Some(t) = cat.tables.get(&table) else {
                continue; // the table was dropped; nothing left to conflict on
            };
            let tree = ClusteredTree::open(&*self.store, t.root_id());
            let mut phantom = false;
            tree.scan_stored_with(|row_id, stored, _| {
                if !phantom && chain_conflicts(&undo, &pinned, &conflicting, row_id, stored)? {
                    phantom = true;
                }
                Ok(())
            })?;
            if phantom {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The index-range half of [`serializable_read_conflict`](Self::serializable_read_conflict):
    /// whether a range in `reads` holds a conflict. An entry in a range that a transaction
    /// `conflicting` accepts created or dead-stamped is a key that entered or left the range after
    /// the snapshot: a phantom the range read would have seen, or a row it saw moving away. An
    /// entry `pinned` sees stands for a row the scan returned, whose chain is checked as for a row
    /// read. A range over an index dropped since adds its table to `whole_tables` instead. The
    /// index latch (rank 4) covers only the entry walk; the reclamation gate (rank 8) is taken
    /// after it is released.
    fn index_range_conflict(
        &self,
        cat: &Catalog,
        reads: &IndexRangeChecks,
        pinned: &ReadView,
        conflicting: &dyn Fn(u64) -> bool,
        whole_tables: &mut Vec<u64>,
    ) -> Result<bool> {
        // Grouped by `(table, index)`, so each index's latch is taken once for all its ranges.
        let mut groups: BTreeMap<(u64, u64), Vec<&IndexRangeRead>> = BTreeMap::new();
        for (table, ranges) in reads {
            for range in ranges.iter() {
                groups.entry((*table, range.index)).or_default().push(range);
            }
        }
        for (&(table, index), ranges) in &groups {
            let Some(t) = cat.tables.get(&table) else {
                continue; // the table was dropped; nothing left to conflict on
            };
            let Some(idx) = cat.indexes.get(&index) else {
                if !whole_tables.contains(&table) {
                    whole_tables.push(table);
                }
                continue;
            };
            // The entry walk holds the index latch; the rows it returned are checked after the
            // latch is released, so inserts into the index do not wait for the base-row reads.
            let mut returned: Vec<u64> = Vec::new();
            {
                let data = idx.data.read().map_err(|_| poisoned())?;
                for range in ranges {
                    let mut found = false;
                    data.scan(
                        &self.store,
                        as_slice_bound(&range.lo),
                        as_slice_bound(&range.hi),
                        false,
                        |_, row_id, metas| {
                            found = metas.iter().any(|m| {
                                conflicting(m.xmin)
                                    || (m.xmax != mvcc::NO_XMAX && conflicting(m.xmax))
                            });
                            if !found && IndexData::entry_visible(metas, pinned) {
                                returned.push(row_id);
                            }
                            Ok(!found)
                        },
                    )?;
                    if found {
                        return Ok(true);
                    }
                }
            }
            returned.sort_unstable();
            returned.dedup();
            let undo = self.reclaim.read()?;
            let tree = ClusteredTree::open(&*self.store, t.root_id());
            for row_id in returned {
                if let Some((stored, _)) = tree.get_stored(row_id)?
                    && chain_conflicts(&undo, pinned, conflicting, row_id, &stored)?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The row-ids of `table` whose entry in `index` under exactly `key` is **visible** to
    /// `view` — the FK lookup primitive (parent-existence and dependent-children checks). The
    /// caller holds the catalog read guard; the index read latch and the reclamation gate are
    /// taken here per lookup.
    fn visible_rows_for_index_key(
        &self,
        cat: &Catalog,
        view: &ReadView,
        index: u64,
        table: u64,
        key: &[u8],
    ) -> Result<Vec<u64>> {
        let Some(idx) = cat.indexes.get(&index) else {
            return Ok(Vec::new());
        };
        let Some(t) = cat.tables.get(&table) else {
            return Ok(Vec::new());
        };
        let data = idx.data.read().map_err(|_| poisoned())?;
        let row_ids = data.rows_for(&self.store, key)?;
        if row_ids.is_empty() {
            return Ok(Vec::new());
        }
        let undo = self.reclaim.read()?;
        let tree = ClusteredTree::open(&*self.store, t.root_id());
        let mut out = Vec::new();
        for (row_id, metas) in row_ids {
            // Entry stamps first (does the reader's visible version of this row carry THIS
            // key?), then the base row — the same 2-hop rule as `index_scan`.
            if !IndexData::entry_visible(&metas, view) {
                continue;
            }
            let Some((stored, _)) = tree.get_stored(row_id)? else {
                continue;
            };
            let (meta, _) = mvcc::decode_row(&stored).ok_or_else(|| corrupt_row(row_id))?;
            if mvcc::visible_version(meta, &undo.arena, view).is_some() {
                out.push(row_id);
            }
        }
        Ok(out)
    }

    /// Replay `ops` newest-first, undoing each write by restoring the exact previous encoded
    /// leaf entry (version header included) — an aborted transaction leaves no version behind.
    /// The caller holds the catalog guard (`Write` iff any op is DDL-shaped); row and index
    /// inverses take the per-object latch, so each single undo step is atomic against concurrent
    /// same-object writers — and MVCC keeps the whole span consistent for readers, because the
    /// undoing transaction is still in `active` (its versions invisible) until `abort` ends it.
    #[allow(
        clippy::too_many_lines,
        reason = "a flat one-arm-per-undo-op dispatcher; splitting it would scatter the rollback semantics"
    )]
    fn undo_ops(&self, cat: &mut CatalogRef<'_>, txn: u64, mut ops: UndoLog) -> Result<()> {
        let store: &PagedStore = &self.store;
        while let Some(op) = ops.pop() {
            match op {
                UndoOp::Inserted { table, row_id } => {
                    if let Some(t) = cat.get().tables.get(&table) {
                        let _w = t.write_rows()?;
                        let tree = ClusteredTree::open(store, t.root_id());
                        if let Some(retired) = tree.delete(row_id)? {
                            self.retire_pages(txn, retired)?;
                        }
                        t.set_root(tree.root());
                    }
                },
                UndoOp::Updated {
                    table,
                    row_id,
                    old,
                    undo_idx,
                } => {
                    if let Some(t) = cat.get().tables.get(&table) {
                        let _w = t.write_rows()?;
                        let mut tree = ClusteredTree::open(store, t.root_id());
                        let retired = tree.update(row_id, &old)?;
                        t.set_root(tree.root());
                        self.retire_pages(txn, retired)?;
                    }
                    // Restoring `old` disconnected the slot this update parked from every
                    // chain. Queue it for purge to free once the abort settles — freeing here
                    // would race a reader mid-walk from the pre-rollback leaf (the leak this
                    // closes was accidentally shielding that walk).
                    self.reclaim.write()?.orphans.push((undo_idx, txn));
                },
                UndoOp::Deleted { table, row_id, old } => {
                    if let Some(t) = cat.get().tables.get(&table) {
                        let _w = t.write_rows()?;
                        let tree = ClusteredTree::open(store, t.root_id());
                        // The delete only stamped `xmax`; clear it again. The undo pointer is
                        // taken from the header as it is NOW, not from `old`: purge may have
                        // unchained the row's history since, and reviving a freed slot index
                        // would later free another row's version.
                        let (old_meta, _) =
                            mvcc::decode_row(&old).ok_or_else(|| corrupt_row(row_id))?;
                        let Some((stored, _)) = tree.get_stored(row_id)? else {
                            return Err(corrupt_row(row_id));
                        };
                        let (mut meta, _) =
                            mvcc::decode_row(&stored).ok_or_else(|| corrupt_row(row_id))?;
                        meta.xmax = old_meta.xmax;
                        tree.update_prefix(row_id, &mvcc::encode_row(meta, &[]))?;
                        t.set_root(tree.root());
                    }
                },
                UndoOp::CreatedTable { table } => {
                    let cat = cat.get_mut()?;
                    // A rolled-back temp table must not leave its id in the non-durable set.
                    cat.nondurable_tables.remove(&table);
                    if let Some(state) = cat.tables.remove(&table) {
                        let root = state.root_id();
                        cat.by_name
                            .remove(&(state.schema.schema.clone(), state.schema.name));
                        // The tree was never visible to a committed state, but a streaming scan
                        // the transaction opened on it may still be alive (it holds no catalog
                        // guard between batches). Queue it like a dropped tree: purge frees it
                        // once no open scan's view can reach it, so an aborted CREATE TABLE
                        // still leaks nothing.
                        self.dropped
                            .lock()
                            .map_err(|_| poisoned())?
                            .push(DroppedPages {
                                txn,
                                root,
                                alive_root: None,
                            });
                    }
                },
                UndoOp::DroppedTable { table, state } => {
                    // The drop is undone: the tree is live again, so un-queue its reclamation.
                    self.dropped
                        .lock()
                        .map_err(|_| poisoned())?
                        .retain(|d| d.root != state.root_id());
                    let cat = cat.get_mut()?;
                    cat.by_name.insert(
                        (state.schema.schema.clone(), state.schema.name.clone()),
                        table,
                    );
                    cat.tables.insert(table, *state);
                },
                UndoOp::CreatedIndex { index } => {
                    let cat = cat.get_mut()?;
                    if let Some(state) = cat.indexes.remove(&index) {
                        Self::forget_layout_change(cat, txn, state.def.table.0)?;
                        cat.forget_index_name(index);
                        // Its trees go the way an aborted CREATE TABLE's does: queued, freed by
                        // purge once the transaction settles.
                        self.queue_index_pages(txn, &state)?;
                    }
                },
                UndoOp::DroppedIndex { index, state } => {
                    // The drop is undone: the trees are live again, so un-queue their reclamation.
                    let root = state.data.read().map_err(|_| poisoned())?.root;
                    self.dropped
                        .lock()
                        .map_err(|_| poisoned())?
                        .retain(|d| d.root != root);
                    let cat = cat.get_mut()?;
                    let key = cat.index_name_key(&state.def);
                    cat.idx_by_name.insert(key, index);
                    cat.indexes.insert(index, *state);
                },
                UndoOp::IndexInserted {
                    index,
                    key,
                    row_id,
                    stamped,
                } => {
                    if let Some(idx) = cat.get().indexes.get(&index) {
                        let mut data = idx.data.write().map_err(|_| poisoned())?;
                        data.remove_inserted(store, &key, row_id, txn)?;
                        // Revive the previous alive range this insert dead-stamped (the row's
                        // key move is being undone).
                        if let Some(old_key) = stamped {
                            data.apply_unstamp(store, &old_key, row_id, txn)?;
                        }
                    }
                },
                UndoOp::IndexDeleted {
                    index,
                    key,
                    row_id,
                    meta,
                } => {
                    if let Some(idx) = cat.get().indexes.get(&index) {
                        let mut data = idx.data.write().map_err(|_| poisoned())?;
                        data.restore_deleted(store, &key, row_id, meta)?;
                    }
                },
                UndoOp::AddedConstraint { table, name } => {
                    if let Some(list) = cat.get_mut()?.constraints.get_mut(&table) {
                        list.retain(|c| c.name != name);
                    }
                },
                UndoOp::DroppedConstraint { table, state } => {
                    cat.get_mut()?
                        .constraints
                        .entry(table)
                        .or_default()
                        .push(*state);
                },
                UndoOp::AddedCheck { table, name } => {
                    if let Some(list) = cat.get_mut()?.checks.get_mut(&table) {
                        list.retain(|c| c.name != name);
                    }
                },
                UndoOp::DroppedCheck { table, state } => {
                    cat.get_mut()?.checks.entry(table).or_default().push(*state);
                },
                UndoOp::AddedForeignKey {
                    name,
                    child_table: _,
                } => {
                    cat.get_mut()?.foreign_keys.remove(&name);
                },
                UndoOp::DroppedForeignKey { state } => {
                    cat.get_mut()?
                        .foreign_keys
                        .insert(state.name.clone(), *state);
                },
                UndoOp::AnalyzedTable { table, previous } => {
                    let cat = cat.get_mut()?;
                    match previous {
                        Some(prev) => cat.stats.insert(table, *prev),
                        None => cat.stats.remove(&table),
                    };
                },
                UndoOp::CreatedSequence { id, name } => {
                    let mut seqs = self.seqs.lock().map_err(|_| poisoned())?;
                    seqs.sequences.remove(&id);
                    seqs.release_name(&name, id);
                },
                UndoOp::DroppedSequence { id, state } => {
                    let mut seqs = self.seqs.lock().map_err(|_| poisoned())?;
                    let name = state.def.name.clone();
                    if let Some((owner, depth)) = seqs.pending_drops.get_mut(&name)
                        && *owner == txn
                    {
                        *depth -= 1;
                        if *depth == 0 {
                            seqs.pending_drops.remove(&name);
                        }
                    }
                    seqs.claim_name(&name, id);
                    seqs.sequences.insert(id, *state);
                },
                UndoOp::AlteredSchema {
                    table,
                    previous,
                    previous_version,
                    new_version,
                } => {
                    let cat = cat.get_mut()?;
                    Self::forget_layout_change(cat, txn, table)?;
                    if let Some(t) = cat.tables.get_mut(&table) {
                        let current_name = t.schema.name.clone();
                        let current_schema = t.schema.schema.clone();
                        // Revert a rename in the by-name index.
                        if current_name != previous.name || current_schema != previous.schema {
                            cat.by_name.remove(&(current_schema, current_name));
                            cat.by_name
                                .insert((previous.schema.clone(), previous.name.clone()), table);
                        }
                        if let Some(t) = cat.tables.get_mut(&table) {
                            t.schema_history.remove(&new_version);
                            t.schema = *previous;
                            t.schema_version = previous_version;
                        }
                    }
                },
                UndoOp::CreatedSchema { id, name } => {
                    let cat = cat.get_mut()?;
                    // A rolled-back temp schema must not leave its id in the non-durable set.
                    cat.nondurable_namespaces.remove(&id);
                    cat.namespaces.remove(&id);
                    cat.ns_by_name.remove(&name);
                },
                UndoOp::DroppedSchema { id, name } => {
                    let cat = cat.get_mut()?;
                    cat.ns_by_name.insert(name.clone(), id);
                    cat.namespaces.insert(id, name);
                },
            }
        }
        Ok(())
    }

    /// Free the arena chain starting at `idx`, returning how many versions were reclaimed. The
    /// caller holds the reclamation gate exclusively.
    fn free_chain(undo: &mut UndoDomain, mut idx: u64) -> usize {
        let mut freed = 0;
        while idx != mvcc::NO_UNDO {
            let Some(slot) = undo
                .arena
                .get_mut(usize::try_from(idx).unwrap_or(usize::MAX))
            else {
                break;
            };
            let Some(version) = slot.take() else {
                break;
            };
            undo.free.push(idx);
            idx = version.meta.undo;
            freed += 1;
        }
        freed
    }

    /// One purge pass: reclaim every version, row, index entry, and dropped-table page
    /// that **no current or future view can reach**.
    ///
    /// A version stamp is *settled* when its transaction has ended and every active
    /// transaction's pinned view sees it — then it is visible to all current views (pinned or
    /// statement-fresh) and to every future one. Purge then:
    ///
    /// - frees the undo chain below a settled newest version (no reader walks past it);
    /// - physically removes a row whose delete (`xmax`) is settled, plus its chain and its
    ///   stale index entries;
    /// - frees the pages of dropped tables whose dropping transaction is settled.
    ///
    /// Purge is **not logged**: it changes no logical content, and recovery replays committed
    /// history into fresh single versions anyway. Structural leaf reclamation (empty/underfull
    /// pages staying in the chain) arrives with page-store persistence; scheduling (background/
    /// incremental cadence) is wired at the composition root — callers invoke this
    /// explicitly for now.
    ///
    /// Latching: the settled-ness snapshot is taken once — settled is monotone (a settled
    /// stamp can never become unsettled: the transaction has ended and every later view sees
    /// it), so acting on the snapshot stays sound while new transactions begin. Each table is
    /// processed under its writer latch **plus the reclamation gate held exclusively**, so no
    /// in-flight scan can chase a freed arena slot or a deallocated page; index entries follow
    /// per index under their write latch (an entry whose row was just removed resolves to
    /// nothing in the interim — the same tolerance `index_scan` always had).
    ///
    /// # Errors
    /// Propagates page-store I/O errors and corruption-class decode failures.
    pub fn purge(&self) -> Result<PurgeStats> {
        self.ensure_healthy()?;
        let snapshot = self.purge_snapshot()?;
        // Purge rewrites rows and index entries in place: a failure part way stops the engine
        // (inside `purge_with`, before the catalog is released).
        self.purge_with(snapshot)
    }

    /// The settlement snapshot a purge pass judges by: the views pinned right now, the
    /// transactions active right now, and the id horizon at this instant. A pass may run any
    /// time later against it; whatever begins after the snapshot is simply unknown to it and is
    /// never treated as settled.
    fn purge_snapshot(&self) -> Result<PurgeSnapshot> {
        let txns = self.txns.lock().map_err(|_| poisoned())?;
        let mut pinned: Vec<ReadView> = txns.txns.values().map(|t| t.pinned.clone()).collect();
        // A transaction reading fresh for a DDL statement goes back to the snapshot it saved, so
        // that snapshot is pinned too: what it sees must outlive the statement.
        pinned.extend(
            txns.txns
                .values()
                .filter_map(|t| t.fresh_reads.as_ref().map(|(_, saved)| saved.clone())),
        );
        pinned.extend(self.scan_views.lock().map_err(|_| poisoned())?.pins());
        Ok(PurgeSnapshot {
            pinned,
            active: txns.active.clone(),
            horizon: txns.next_txn_id,
        })
    }

    /// [`purge`](Self::purge) against a snapshot taken earlier by
    /// [`purge_snapshot`](Self::purge_snapshot).
    #[allow(
        clippy::too_many_lines,
        reason = "one linear pass: batched row reclamation, then index-entry sweep, orphan-slot \
                  reclamation, and dropped-tree reclamation — splitting the phases would scatter \
                  the shared `settled` snapshot they all read"
    )]
    fn purge_with(&self, snapshot: PurgeSnapshot) -> Result<PurgeStats> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        // A pass that fails part way stops the engine while it still holds the catalog, so no
        // checkpoint (which needs the catalog exclusively) can publish the half-done pass.
        let pass = self.purge_pass(&cat, snapshot);
        let pass = self.guarded(pass);
        drop(cat);
        pass
    }

    /// The body of [`purge_with`](Self::purge_with), under the catalog guard it holds.
    #[allow(
        clippy::too_many_lines,
        reason = "one purge pass: row sweep, index sweep and arena reclaim share their settlement \
                  snapshot and batch cursor"
    )]
    fn purge_pass(&self, cat: &Catalog, snapshot: PurgeSnapshot) -> Result<PurgeStats> {
        let mut stats = PurgeStats::default();
        let PurgeSnapshot {
            pinned,
            active,
            horizon,
        } = snapshot;
        // A stamp is settled only when the snapshot can vouch for it: minted before the horizon
        // (a transaction that began after the snapshot is neither in `active` nor pinned by any
        // view it holds, and would otherwise pass vacuously while still running), not active,
        // and seen as ended by every pinned view.
        let settled =
            |x: u64| x < horizon && !active.contains(&x) && pinned.iter().all(|v| v.sees(x));

        // A pass that dirties pages faster than a checkpoint can clean them would grow the page
        // cache without bound (the pass holds the catalog, so no checkpoint can interleave). It
        // stops once the changed pages fill half the cache, after the current table's index
        // sweep so no removed row leaves an entry behind; the next pass resumes (settlement is
        // monotone, so nothing is lost by stopping).
        let mut yield_to_checkpoint = false;
        for (&table, t) in &cat.tables {
            // A pass that starts, or reaches a table, under pressure changes nothing more. While
            // the pressure lasts (a long transaction holding off the checkpoint, say) passes stop
            // here, and the tables after this one wait for the next checkpoint: nothing can be
            // purged without changing pages.
            if self.page_cache_needs_checkpoint() {
                tracing::debug!("purge stops early: changed pages fill the page cache");
                break;
            }
            let mut removed_rows: HashSet<u64> = HashSet::new();
            // Incremental row reclamation: process the tree in row-id batches, dropping the writer
            // latch and reclamation gate between batches so a concurrent writer interleaves instead
            // of stalling for the whole pass (the range-UPDATE latch-contention fix). `settled` is
            // monotone — a stamp settled at the snapshot above never un-settles — so the snapshot
            // stays valid across releases. Each batch re-opens the tree (an interleaved write may
            // have moved the root) and resumes at the next row-id via `scan_from_with`; a row that a
            // writer changed in the gap is simply seen fresh in a later batch (its new stamp is not
            // settled by this pass's snapshot, so it is left for the next pass).
            //
            // A table whose rows have not changed since a sweep that read them all and left
            // nothing for later holds nothing to purge, so its rows are not read again. The
            // generation is read before the sweep: a change it misses bumps the generation
            // past it, and the next pass sweeps again.
            let swept_gen = t.purge_gen.load(Ordering::Acquire);
            let sweep = t.purge_clean_gen.load(Ordering::Acquire) != swept_gen;
            if sweep {
                stats.tables_swept += 1;
            }
            let mut left_for_later = false;
            let mut swept_all = false;
            let mut cursor = 0u64;
            let mut batch: Vec<(u64, Vec<u8>)> = Vec::with_capacity(PURGE_ROW_BATCH);
            loop {
                if !sweep {
                    break;
                }
                // Checked before a batch as well as after one, so a pass under pressure never
                // dirties another batch.
                if self.page_cache_needs_checkpoint() {
                    yield_to_checkpoint = true;
                    break;
                }
                batch.clear();
                let mut last_key = None;
                {
                    let _w = t.write.lock().map_err(|_| poisoned())?;
                    let mut undo = self.reclaim.write()?;
                    // The root cannot move within a batch: `delete` never merges/shrinks (underfull
                    // leaves stay chained here) and the `undo=NO_UNDO` rewrite is byte-identical in
                    // size (never splits). Read the batch's rows first, then reclaim under the same
                    // hold, so the in-batch reclamation never disturbs its own scan.
                    let tree = ClusteredTree::open(&*self.store, t.root_id());
                    // Headers only: a chained row's chain is never reassembled here, so the pass
                    // holds the gate for the leaf walk, not for the size of the rows.
                    tree.scan_from_stored_with(cursor, |row_id, stored, _| {
                        batch.push((row_id, stored.to_vec()));
                        last_key = Some(row_id);
                        Ok(batch.len() < PURGE_ROW_BATCH)
                    })?;
                    for (row_id, stored) in &batch {
                        let (meta, _) =
                            mvcc::decode_row(stored).ok_or_else(|| corrupt_row(*row_id))?;
                        if meta.xmax != mvcc::NO_XMAX && settled(meta.xmax) {
                            // Every view sees the delete: the row and its whole history are dead.
                            stats.versions_reclaimed += Self::free_chain(&mut undo, meta.undo);
                            // Under the reclamation gate no scan is mid-walk, and every view
                            // sees the delete, so the row's overflow chain is freed at once.
                            if let Some(retired) = tree.delete(*row_id)? {
                                for page in retired.0 {
                                    self.store.deallocate_page(page)?;
                                    stats.pages_reclaimed += 1;
                                }
                            }
                            removed_rows.insert(*row_id);
                            stats.rows_removed += 1;
                        } else if meta.undo != mvcc::NO_UNDO && settled(meta.xmin) {
                            // Every view sees the newest version: nobody walks the chain below it.
                            stats.versions_reclaimed += Self::free_chain(&mut undo, meta.undo);
                            let header = mvcc::encode_row(
                                RowMeta {
                                    xmin: meta.xmin,
                                    xmax: meta.xmax,
                                    undo: mvcc::NO_UNDO,
                                },
                                &[],
                            );
                            tree.update_prefix(*row_id, &header)?;
                        }
                        // A delete or an older version some view may still need: a later
                        // pass has work here.
                        left_for_later |= (meta.xmax != mvcc::NO_XMAX && !settled(meta.xmax))
                            || (meta.xmax == mvcc::NO_XMAX
                                && meta.undo != mvcc::NO_UNDO
                                && !settled(meta.xmin));
                    }
                } // release the writer latch + reclamation gate — writers interleave here
                // A short batch means `scan_from_with` reached the end of the tree.
                if batch.len() < PURGE_ROW_BATCH {
                    swept_all = true;
                    break;
                }
                if self.page_cache_needs_checkpoint() {
                    yield_to_checkpoint = true;
                    break;
                }
                match last_key {
                    Some(k) => cursor = k.saturating_add(1),
                    None => break,
                }
            }
            if swept_all && !left_for_later {
                t.purge_clean_gen.store(swept_gen, Ordering::Release);
            }
            for idx in cat.indexes.values().filter(|i| i.def.table.0 == table) {
                // A range is reclaimed with its removed row, or once its dead-stamp is settled
                // (every present and future view sees the supersession: nobody can resolve this
                // key to that row through it anymore).
                let mut data = idx.data.write().map_err(|_| poisoned())?;
                stats.index_entries_removed += data.purge(&self.store, &removed_rows, &settled)?;
            }
            if yield_to_checkpoint || self.page_cache_needs_checkpoint() {
                tracing::debug!("purge stops early: changed pages fill the page cache");
                break;
            }
        }

        // Orphaned arena slots (aborted UPDATEs disconnected their parked versions): freed once
        // the aborting transaction is settled — no view concurrent with it remains, so no reader
        // can still be walking a chain through the pre-rollback leaf into the slot.
        {
            let mut undo = self.reclaim.write()?;
            let orphans = std::mem::take(&mut undo.orphans);
            for (slot, txn) in orphans {
                if settled(txn) {
                    if let Some(entry) = undo
                        .arena
                        .get_mut(usize::try_from(slot).unwrap_or(usize::MAX))
                        && entry.take().is_some()
                    {
                        undo.free.push(slot);
                        stats.versions_reclaimed += 1;
                    }
                } else {
                    undo.orphans.push((slot, txn));
                }
            }
        }

        self.reclaim_dropped_and_retired(&settled, &mut stats)?;
        Ok(stats)
    }

    /// Free the pages of dropped trees and retired overflow chains whose transactions `settled`
    /// vouches for: the page-reclaiming tail of a purge pass. The caller holds the catalog read
    /// guard, as a purge pass does.
    fn reclaim_dropped_and_retired(
        &self,
        settled: &dyn Fn(u64) -> bool,
        stats: &mut PurgeStats,
    ) -> Result<()> {
        // Dropped trees: processed in place under the dropped-queue lock (so a concurrent
        // rollback un-queueing its table serializes with this pass) and the reclamation gate
        // (so no in-flight scan of a just-dropped table can touch a deallocated page).
        {
            let mut dropped = self.dropped.lock().map_err(|_| poisoned())?;
            let _gate = self.reclaim.write()?;
            // An entry leaves the queue only once its pages are known: a tree that cannot be
            // walked stays queued for a later pass, rather than being forgotten and its pages
            // leaked. After any failure every later entry stays queued untouched. An entry whose
            // pages were partly freed when a deallocation failed is not requeued, since a retry
            // would free its first pages twice.
            let mut keep: Vec<DroppedPages> = Vec::with_capacity(dropped.len());
            let mut failure = None;
            for entry in std::mem::take(&mut *dropped) {
                if failure.is_some() || !settled(entry.txn) {
                    keep.push(entry);
                    continue;
                }
                match self.dropped_tree_pages(&entry) {
                    Ok(pages) => {
                        if entry.alive_root.is_none() {
                            stats.tables_reclaimed += 1;
                        }
                        failure = self.deallocate_all(pages, stats).err();
                    },
                    Err(e) => {
                        failure = Some(e);
                        keep.push(entry);
                    },
                }
            }
            *dropped = keep;
            if let Some(e) = failure {
                return Err(e);
            }
        }
        // Retired overflow chains: same gate, same settlement rule as a dropped tree.
        {
            let mut retired = self.retired.lock().map_err(|_| poisoned())?;
            let _gate = self.reclaim.write()?;
            let mut keep: Vec<RetiredPages> = Vec::with_capacity(retired.len());
            let mut failure = None;
            for entry in std::mem::take(&mut *retired) {
                if failure.is_some() || !settled(entry.txn) {
                    keep.push(entry);
                } else {
                    failure = self.deallocate_all(entry.pages, stats).err();
                }
            }
            *retired = keep;
            if let Some(e) = failure {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Deallocate `pages`, counting each one freed, and stop at the first failure.
    fn deallocate_all(
        &self,
        pages: Vec<nusadb_core::PageId>,
        stats: &mut PurgeStats,
    ) -> Result<()> {
        for page in pages {
            self.store.deallocate_page(page)?;
            stats.pages_reclaimed += 1;
        }
        Ok(())
    }

    /// Every page of the dropped tree (a table's, or an index's two) queued as `entry`.
    fn dropped_tree_pages(&self, entry: &DroppedPages) -> Result<Vec<nusadb_core::PageId>> {
        match entry.alive_root {
            None => ClusteredTree::open(&*self.store, entry.root).pages(),
            Some(alive_root) => {
                let mut pages = KeyTree::open(&self.store, entry.root).pages()?;
                pages.extend(KeyTree::open(&self.store, alive_root).pages()?);
                Ok(pages)
            },
        }
    }

    /// Free the pages every settled dropped tree and retired overflow chain holds, without the
    /// row and index sweep of a full purge: what a checkpoint runs first, so those pages stay
    /// out of the image. Returns the pages freed.
    fn reclaim_settled_pages(&self) -> Result<usize> {
        let PurgeSnapshot {
            pinned,
            active,
            horizon,
        } = self.purge_snapshot()?;
        let settled =
            |x: u64| x < horizon && !active.contains(&x) && pinned.iter().all(|v| v.sees(x));
        let _cat = self.catalog.read().map_err(|_| poisoned())?;
        let mut stats = PurgeStats::default();
        self.reclaim_dropped_and_retired(&settled, &mut stats)?;
        Ok(stats.pages_reclaimed)
    }

    /// Pages currently allocated in the backing store — observability for purge verification
    /// and ops counters.
    ///
    /// # Errors
    /// Fails only on a poisoned store lock.
    pub fn live_pages(&self) -> Result<usize> {
        self.store.live_pages()
    }

    /// Every stored row version's MVCC stamps — [`VersionMetadata`], the newest version of each
    /// row plus every parked version on its undo chain. The DST prefix-replay oracle's
    /// observability hook: recovery must never mis-stamp version metadata.
    ///
    /// # Errors
    /// Fails on a poisoned latch, page-store I/O, or a corrupt row.
    pub fn version_metadata(&self) -> Result<VersionMetadata> {
        let cat = self.catalog.read().map_err(|_| poisoned())?;
        // The reclamation gate pins every arena slot this walk can reach (the DST oracle runs
        // this on quiesced engines, but the guard keeps it honest under concurrency too).
        let undo = self.reclaim.read()?;
        let mut out = Vec::new();
        for (&table_id, t) in &cat.tables {
            let tree = ClusteredTree::open(&*self.store, t.root_id());
            let mut heads = Vec::new();
            tree.scan_stored_with(|row_id, stored, _| {
                let (meta, _) = mvcc::decode_row(stored).ok_or_else(|| corrupt_row(row_id))?;
                heads.push((row_id, meta));
                Ok(())
            })?;
            for (row_id, mut meta) in heads {
                loop {
                    let xmax = (meta.xmax != mvcc::NO_XMAX).then_some(TxnId(meta.xmax));
                    out.push((TableId(table_id), tid_of(row_id), TxnId(meta.xmin), xmax));
                    if meta.undo == mvcc::NO_UNDO {
                        break;
                    }
                    let Some(Some(prev)) = undo
                        .arena
                        .get(usize::try_from(meta.undo).unwrap_or(usize::MAX))
                    else {
                        break;
                    };
                    meta = prev.meta;
                }
            }
        }
        Ok(out)
    }
}

/// One row version's stamps as reported by [`BtreeEngine::version_metadata`]:
/// `(table, tid, xmin, xmax)` — `xmax` is `None` while the version is live.
pub type VersionMetadata = Vec<(TableId, Tid, TxnId, Option<TxnId>)>;

/// What one [`BtreeEngine::purge`] pass reclaimed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PurgeStats {
    /// Undo-arena versions freed (slots recycled through the free list).
    pub versions_reclaimed: usize,
    /// Rows physically removed from their leaves (settled deletes).
    pub rows_removed: usize,
    /// Stale index entries dropped alongside removed rows.
    pub index_entries_removed: usize,
    /// Dropped tables whose trees were reclaimed.
    pub tables_reclaimed: usize,
    /// Pages returned to the store's free list from reclaimed trees.
    pub pages_reclaimed: usize,
    /// Tables whose rows the pass read. A table whose rows have not changed since a pass read
    /// them all and found nothing left to purge later is not read again.
    pub tables_swept: usize,
}

#[cfg(test)]
mod tests {
    use nusadb_core::engine::{ColumnDef, TableDef};
    use nusadb_core::{ColumnType, IsolationLevel, StorageEngine};

    use super::*;

    fn t_def() -> TableDef {
        TableDef {
            schema: "public".to_owned(),
            name: "t".to_owned(),
            columns: vec![ColumnDef {
                name: "v".to_owned(),
                ty: ColumnType::Bytes,
                nullable: false,
            }],
        }
    }

    /// A transaction keeps one undo entry per row and per index entry it writes until it ends,
    /// so a large one is mostly its undo list: the entry must stay small, with the state of a
    /// dropped object kept behind a box.
    #[test]
    fn undo_entry_stays_small() {
        assert!(
            std::mem::size_of::<UndoOp>() <= 64,
            "UndoOp is {} bytes",
            std::mem::size_of::<UndoOp>()
        );
    }

    /// A table of `rows` rows of about 110 bytes and `chained` rows long enough for overflow
    /// chains, committed.
    fn table_with_pages(engine: &BtreeEngine, rows: u32, chained: u32) -> TableId {
        let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        let table = engine.create_table(txn, &t_def()).unwrap();
        for i in 0..rows {
            let row = format!("row-{i:05}-{}", "z".repeat(100));
            engine.insert(txn, table, row.as_bytes()).unwrap();
        }
        for i in 0..chained {
            engine
                .insert(txn, table, &vec![u8::try_from(i % 251).unwrap(); 20_000])
                .unwrap();
        }
        engine.commit(txn).unwrap();
        table
    }

    /// Counting a table's pages walks it in pieces, letting go of the reclamation gate between
    /// them, and still reaches every page of the tree and of its overflow chains.
    #[test]
    fn a_table_is_counted_in_pieces_and_completely() {
        let dir = tempfile::tempdir().unwrap();
        let engine = BtreeEngine::open(dir.path().join("btree.wal")).unwrap();
        let table = table_with_pages(&engine, 30_000, 40);
        let root = engine.catalog.read().unwrap().tables[&table.0].root_id();
        let all = ClusteredTree::open(&*engine.store, root)
            .pages()
            .unwrap()
            .len() as u64;
        assert!(all > 2 * PAGE_COUNT_BATCH, "{all} pages");
        PAGE_COUNT_PIECES.with(|n| n.set(0));
        assert_eq!(engine.table_page_count(table).unwrap(), Some(all));
        let pieces = PAGE_COUNT_PIECES.with(std::cell::Cell::get) as u64;
        assert!(
            pieces >= all / PAGE_COUNT_BATCH,
            "{pieces} pieces for {all} pages"
        );
        assert_eq!(
            engine.table_page_count(TableId(table.0 + 1000)).unwrap(),
            None
        );
    }

    /// While the engine holds new transactions back for a checkpoint, counting a table's pages
    /// stops and reports no count, so the reader's transaction can end.
    #[test]
    fn counting_a_table_gives_way_to_a_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let engine = BtreeEngine::open(dir.path().join("btree.wal")).unwrap();
        let table = table_with_pages(&engine, 3_000, 0);
        engine.admission_paused_flag.store(true, Ordering::Release);
        assert_eq!(engine.table_page_count(table).unwrap(), None);
        engine.admission_paused_flag.store(false, Ordering::Release);
        assert!(
            engine
                .table_page_count(table)
                .unwrap()
                .is_some_and(|n| n > 0)
        );
    }

    /// A writer waiting for the reclamation gate gets it between the pieces of a page count,
    /// instead of waiting for the whole walk while the walk takes the gate back again and again.
    #[test]
    fn writers_get_the_gate_between_the_pieces_of_a_page_count() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(BtreeEngine::open(dir.path().join("btree.wal")).unwrap());
        let table = table_with_pages(&engine, 400_000, 0);
        let counter = Arc::clone(&engine);
        let started = std::time::Instant::now();
        let walks = std::thread::spawn(move || {
            for _ in 0..100 {
                assert!(counter.table_page_count(table).unwrap().is_some());
            }
            started.elapsed()
        });
        let mut longest = std::time::Duration::ZERO;
        while !walks.is_finished() {
            let asked = std::time::Instant::now();
            drop(engine.reclaim.write().unwrap());
            longest = longest.max(asked.elapsed());
        }
        let walked = walks.join().unwrap();
        // Without the handoff one write waits for most of the walks.
        assert!(
            longest * 10 < walked,
            "a write waited {longest:?} during {walked:?} of walks"
        );
    }

    /// Rolling back an update takes the reclamation gate's write side to queue the parked version
    /// for purge. That write waits its turn between the pieces of a page count like every other,
    /// so a rollback is not held for a whole walk of a large table.
    #[test]
    fn a_rollback_gets_the_gate_between_the_pieces_of_a_page_count() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(BtreeEngine::open(dir.path().join("btree.wal")).unwrap());
        let large = table_with_pages(&engine, 400_000, 0);
        let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        let small = TableDef {
            name: "small".to_owned(),
            ..t_def()
        };
        let small = engine.create_table(txn, &small).unwrap();
        let tid = engine.insert(txn, small, b"before").unwrap();
        engine.commit(txn).unwrap();
        let counter = Arc::clone(&engine);
        let started = std::time::Instant::now();
        let walks = std::thread::spawn(move || {
            for _ in 0..100 {
                assert!(counter.table_page_count(large).unwrap().is_some());
            }
            started.elapsed()
        });
        let mut longest = std::time::Duration::ZERO;
        let mut rollbacks = 0_u32;
        while !walks.is_finished() {
            let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
            engine.update(txn, small, tid, b"after").unwrap();
            let asked = std::time::Instant::now();
            engine.rollback(txn).unwrap();
            longest = longest.max(asked.elapsed());
            rollbacks += 1;
        }
        let walked = walks.join().unwrap();
        assert!(rollbacks > 0);
        // Without the handoff one rollback waits for most of the walks.
        assert!(
            longest * 10 < walked,
            "a rollback waited {longest:?} during {walked:?} of walks"
        );
    }

    fn inserted(row_id: u64) -> UndoOp {
        UndoOp::Inserted { table: 1, row_id }
    }

    fn rows_of(log: &UndoLog) -> Vec<u64> {
        log.iter()
            .map(|op| match op {
                UndoOp::Inserted { row_id, .. } => *row_id,
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    /// The chunked undo list keeps order through push, append, a split at any position (a
    /// savepoint) and pop, and no chunk grows past its size.
    #[test]
    fn the_undo_list_keeps_its_order_in_chunks() {
        let total = UNDO_CHUNK as u64 * 3 + 7;
        for at in [
            0,
            1,
            UNDO_CHUNK - 1,
            UNDO_CHUNK,
            UNDO_CHUNK + 1,
            UNDO_CHUNK * 3,
            total as usize,
            total as usize + 5,
        ] {
            let mut log = UndoLog::default();
            for row in 0..total / 2 {
                log.push(inserted(row));
            }
            let mut run = UndoLog::default();
            for row in total / 2..total {
                run.push(inserted(row));
            }
            log.append(run);
            assert_eq!(log.len(), total as usize);
            assert_eq!(rows_of(&log), (0..total).collect::<Vec<_>>());
            let tail = log.split_off(at);
            let at = at.min(total as usize);
            assert_eq!(log.len(), at);
            assert_eq!(tail.len(), total as usize - at);
            assert_eq!(rows_of(&log), (0..at as u64).collect::<Vec<_>>());
            assert_eq!(rows_of(&tail), (at as u64..total).collect::<Vec<_>>());
            // The list goes on growing after a split, in chunks no larger than before.
            log.push(inserted(1000));
            assert!(log.chunks.iter().all(|c| c.len() <= UNDO_CHUNK));
            assert_eq!(log.iter().next_back().map(|_| ()), Some(()));
            let mut popped = Vec::new();
            let mut tail = tail;
            while let Some(UndoOp::Inserted { row_id, .. }) = tail.pop() {
                popped.push(row_id);
            }
            assert!(tail.is_empty());
            assert_eq!(popped, (at as u64..total).rev().collect::<Vec<_>>());
        }
    }

    /// The room the chunks of `log` hold, in entries.
    fn capacity_of(log: &UndoLog) -> usize {
        log.chunks.iter().map(Vec::capacity).sum()
    }

    /// A run of `n` entries numbered from `from`, built the way a write run builds its own.
    fn run_of(from: u64, n: u64) -> UndoLog {
        let mut run = UndoLog::default();
        for row in from..from + n {
            run.push(inserted(row));
        }
        run
    }

    /// Every chunk but the last is full, so the list holds room for at most one chunk more than
    /// its entries, whatever sizes of run came in.
    fn assert_compact(log: &UndoLog) {
        let last = log.chunks.len().saturating_sub(1);
        for (i, chunk) in log.chunks.iter().enumerate() {
            assert!(!chunk.is_empty(), "empty chunk {i} of {}", log.chunks.len());
            assert!(
                chunk.capacity() <= UNDO_CHUNK,
                "chunk {i} holds {}",
                chunk.capacity()
            );
            if i < last {
                assert_eq!(
                    chunk.len(),
                    chunk.capacity(),
                    "chunk {i} of {} not full",
                    last + 1
                );
            }
        }
        assert!(
            capacity_of(log) <= log.len() + UNDO_CHUNK,
            "room for {} entries, {} held",
            capacity_of(log),
            log.len()
        );
    }

    /// A transaction that appends one-entry runs, as one insert into an indexed table does for
    /// each index, holds its entries in shared chunks: not one chunk per entry.
    #[test]
    fn one_entry_runs_share_the_chunks_of_the_undo_list() {
        let n = UNDO_CHUNK as u64 * 5 + 3;
        let mut log = UndoLog::default();
        for row in 0..n {
            log.append(run_of(row, 1));
        }
        assert_eq!(log.len(), n as usize);
        assert_eq!(rows_of(&log), (0..n).collect::<Vec<_>>());
        assert!(
            log.chunks.len() <= (n as usize).div_ceil(UNDO_CHUNK) + 1,
            "{} chunks for {n} entries",
            log.chunks.len()
        );
        assert_compact(&log);
    }

    /// A run made for fewer entries than a chunk holds allocates only the room it needs; a
    /// longer one goes on in full chunks.
    #[test]
    fn a_short_run_allocates_only_its_own_room() {
        for (entries, first) in [(1, 1), (3, 3), (256, 256), (UNDO_CHUNK, UNDO_CHUNK)] {
            let mut run = UndoLog::for_run(entries);
            for row in 0..entries as u64 {
                run.push(inserted(row));
            }
            assert_eq!(run.chunks.len(), 1);
            assert_eq!(capacity_of(&run), first);
        }
        let mut run = UndoLog::for_run(10);
        for row in 0..UNDO_CHUNK as u64 {
            run.push(inserted(row));
        }
        assert_eq!(
            run.chunks.iter().map(Vec::capacity).collect::<Vec<_>>(),
            [10, UNDO_CHUNK]
        );
        let mut log = UndoLog::default();
        log.push(inserted(0));
        log.append(run);
        assert_eq!(rows_of(&log)[..3], [0, 0, 1]);
        assert_eq!(log.len(), UNDO_CHUNK + 1);
        assert_compact(&log);
    }

    /// Runs of every size, mixed with single pushes, keep their order and leave the list
    /// compact; popping and splitting it after that still give the entries back in order.
    #[test]
    fn mixed_runs_keep_the_order_of_the_undo_list() {
        let half = UNDO_CHUNK as u64 / 2;
        let full = UNDO_CHUNK as u64;
        let sizes = [
            1,
            0,
            3,
            half,
            1,
            half - 1,
            half + 1,
            full,
            2,
            full - 1,
            full + 1,
            full * 2 + 17,
            7,
            256,
            256,
            1,
            500,
            1,
        ];
        let mut log = UndoLog::default();
        let mut next = 0_u64;
        for (i, &n) in sizes.iter().cycle().take(sizes.len() * 3).enumerate() {
            if i % 4 == 3 {
                log.push(inserted(next));
                next += 1;
            }
            log.append(run_of(next, n));
            next += n;
            assert_eq!(log.len(), next as usize);
            assert_compact(&log);
        }
        assert_eq!(rows_of(&log), (0..next).collect::<Vec<_>>());
        // A split anywhere (a savepoint) leaves both halves in order, and the list grows on.
        for at in [next as usize - 1, next as usize / 2 + 3, 700, 1] {
            let len = log.len() as u64;
            let mut tail = log.split_off(at);
            assert_eq!(rows_of(&log), (0..at as u64).collect::<Vec<_>>());
            let mut popped = Vec::new();
            while let Some(UndoOp::Inserted { row_id, .. }) = tail.pop() {
                popped.push(row_id);
            }
            assert_eq!(popped, (at as u64..len).rev().collect::<Vec<_>>());
            let from = at as u64;
            log.append(run_of(from, 300));
            log.push(inserted(from + 300));
            assert_eq!(rows_of(&log), (0..=from + 300).collect::<Vec<_>>());
            assert_compact(&log);
        }
    }

    /// A table `t` with `count` indexes over its one column, the first unique, committed.
    fn table_with_indexes(engine: &BtreeEngine, count: usize) -> (TableId, Vec<IndexId>) {
        let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        let table = engine.create_table(txn, &t_def()).unwrap();
        let indexes = (0..count)
            .map(|i| {
                let def = IndexDef {
                    name: format!("t_v{i}"),
                    table,
                    columns: vec!["v".to_owned()],
                    key_exprs: Vec::new(),
                    predicate: None,
                    include: Vec::new(),
                    kind: IndexKind::BTree,
                    unique: i == 0,
                };
                engine.create_index(txn, &def).unwrap()
            })
            .collect();
        engine.commit(txn).unwrap();
        (table, indexes)
    }

    /// The row a key names: four big-endian bytes.
    fn key_row(key: &[u8]) -> u32 {
        u32::from_be_bytes(key.try_into().unwrap())
    }

    /// The rows `txn` sees in `table`, in order.
    fn rows_in(engine: &BtreeEngine, txn: TxnId, table: TableId) -> Vec<u32> {
        let mut scan = engine.scan(txn, table).unwrap();
        let mut out = Vec::new();
        while let Some((_, tuple)) = scan.try_next().unwrap() {
            out.push(key_row(&tuple));
        }
        out.sort_unstable();
        out
    }

    /// The rows `txn` finds through `index`, in key order.
    fn rows_through(engine: &BtreeEngine, txn: TxnId, index: IndexId) -> Vec<u32> {
        let mut scan = engine
            .index_scan(
                txn,
                index,
                std::ops::Bound::Unbounded,
                std::ops::Bound::Unbounded,
            )
            .unwrap();
        let mut out = Vec::new();
        while let Some((_, tuple)) = scan.try_next().unwrap() {
            out.push(key_row(&tuple));
        }
        out
    }

    /// Insert rows `from..to` of `table` one at a time, each with its entry in every index.
    fn insert_one_by_one(
        engine: &BtreeEngine,
        txn: TxnId,
        (table, indexes): (TableId, &[IndexId]),
        from: u32,
        to: u32,
    ) {
        for row in from..to {
            let key = row.to_be_bytes();
            let tid = engine.insert(txn, table, &key).unwrap();
            for &index in indexes {
                engine.index_insert(txn, index, &key, tid).unwrap();
            }
        }
    }

    /// Many single-row inserts into a table with several indexes, in one transaction, keep an
    /// undo list whose room stays close to its entries.
    #[test]
    fn single_row_index_inserts_keep_the_undo_list_compact() {
        let engine = BtreeEngine::new();
        let (table, indexes) = table_with_indexes(&engine, 4);
        let rows = 3_000_u32;
        let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        insert_one_by_one(&engine, txn, (table, &indexes), 0, rows);
        let entries = rows as usize * (1 + indexes.len());
        let txns = engine.txns.lock().unwrap();
        let undo = &txns.txns[&txn.0].undo;
        assert_eq!(undo.len(), entries);
        assert!(
            undo.chunks.len() <= entries.div_ceil(UNDO_CHUNK) + 1,
            "{} chunks for {entries} entries",
            undo.chunks.len()
        );
        assert_compact(undo);
        drop(txns);
        engine.rollback(txn).unwrap();
        let check = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        assert!(rows_in(&engine, check, table).is_empty());
        for &index in &indexes {
            assert!(rows_through(&engine, check, index).is_empty());
        }
        engine.commit(check).unwrap();
    }

    /// A rollback to a savepoint taken between single-row inserts, batches and index runs of
    /// every size undoes exactly the work after it, and the transaction commits the rest.
    #[test]
    fn a_savepoint_rollback_after_mixed_runs_restores_the_rows_before_it() {
        let engine = BtreeEngine::new();
        let (table, indexes) = table_with_indexes(&engine, 3);
        let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        // Rows 0..kept: one at a time, then a batch, then one at a time again.
        let batch = |from: u32, to: u32| {
            let tuples: Vec<Vec<u8>> = (from..to).map(|r| r.to_be_bytes().to_vec()).collect();
            let tids = engine.insert_batch(txn, table, &tuples).unwrap();
            for &index in &indexes {
                let entries = tuples.iter().cloned().zip(tids.iter().copied()).collect();
                engine.index_insert_batch(txn, index, entries).unwrap();
            }
        };
        insert_one_by_one(&engine, txn, (table, &indexes), 0, 700);
        batch(700, 1_500);
        insert_one_by_one(&engine, txn, (table, &indexes), 1_500, 1_601);
        let kept = 1_601;
        engine.savepoint(txn, "s").unwrap();
        insert_one_by_one(&engine, txn, (table, &indexes), kept, 2_000);
        batch(2_000, 2_003);
        batch(2_003, 3_300);
        insert_one_by_one(&engine, txn, (table, &indexes), 3_300, 3_400);
        assert_eq!(rows_in(&engine, txn, table).len(), 3_400);
        engine.rollback_to(txn, "s").unwrap();
        let before: Vec<u32> = (0..kept).collect();
        assert_eq!(rows_in(&engine, txn, table), before);
        for &index in &indexes {
            assert_eq!(rows_through(&engine, txn, index), before);
        }
        // The savepoint is still there and the list grows on after the rollback.
        insert_one_by_one(&engine, txn, (table, &indexes), 5_000, 5_010);
        engine.rollback_to(txn, "s").unwrap();
        assert_eq!(rows_in(&engine, txn, table), before);
        insert_one_by_one(&engine, txn, (table, &indexes), kept, kept + 5);
        engine.commit(txn).unwrap();
        let check = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        let committed: Vec<u32> = (0..kept + 5).collect();
        assert_eq!(rows_in(&engine, check, table), committed);
        for &index in &indexes {
            assert_eq!(rows_through(&engine, check, index), committed);
        }
        engine.commit(check).unwrap();
    }

    /// Live pages of a database that only ever held an empty catalog, checkpointed and reopened.
    fn empty_database_pages() -> usize {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        BtreeEngine::open(&wal).unwrap().checkpoint().unwrap();
        BtreeEngine::open(&wal).unwrap().live_pages().unwrap()
    }

    /// A dropped table still waiting for purge when a checkpoint runs leaves no page behind a
    /// restart: its queue entry is gone then, so the image names its pages for freeing at open.
    #[test]
    fn a_tree_still_queued_at_a_checkpoint_is_freed_at_open() {
        let level = IsolationLevel::ReadCommitted;
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        {
            let engine = BtreeEngine::open(&wal).unwrap();
            let txn = engine.begin(level).unwrap();
            let table = engine.create_table(txn, &t_def()).unwrap();
            for i in 0..3000_u32 {
                engine
                    .insert(
                        txn,
                        table,
                        format!("row-{i:05}-{}", "z".repeat(100)).as_bytes(),
                    )
                    .unwrap();
            }
            engine.commit(txn).unwrap();
            let txn = engine.begin(level).unwrap();
            engine.drop_table(txn, table).unwrap();
            engine.commit(txn).unwrap();
            // As if the drop committed after the checkpoint's own reclamation ran: still queued.
            engine.dropped.lock().unwrap()[0].txn = u64::MAX;
            engine.checkpoint().unwrap();
            assert_eq!(engine.dropped.lock().unwrap().len(), 1);
        }
        let reopened = BtreeEngine::open(&wal).unwrap();
        assert_eq!(reopened.live_pages().unwrap(), empty_database_pages());
    }

    /// A queued tree whose pages cannot be read stays queued, with every entry after it, instead
    /// of being dropped from the queue and its pages leaked.
    #[test]
    fn a_queued_tree_that_cannot_be_walked_stays_queued() {
        let level = IsolationLevel::ReadCommitted;
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        {
            let engine = BtreeEngine::open(&wal).unwrap();
            let txn = engine.begin(level).unwrap();
            let table = engine.create_table(txn, &t_def()).unwrap();
            for i in 0..3000_u32 {
                engine
                    .insert(
                        txn,
                        table,
                        format!("row-{i:05}-{}", "z".repeat(100)).as_bytes(),
                    )
                    .unwrap();
            }
            engine.commit(txn).unwrap();
            engine.checkpoint().unwrap();
        }
        let engine = BtreeEngine::open(&wal).unwrap();
        let table = engine.lookup_table("t").unwrap().unwrap().id;
        let txn = engine.begin(level).unwrap();
        engine.drop_table(txn, table).unwrap();
        engine.commit(txn).unwrap();
        // Damage the image's pages on disk; the dropped tree was never loaded, so walking it
        // reads them.
        for entry in std::fs::read_dir(dir.path().join("btree.wal.pages")).unwrap() {
            let path = entry.unwrap().path();
            let mut bytes = std::fs::read(&path).unwrap();
            for page in 0..bytes.len() / nusadb_core::PAGE_SIZE {
                bytes[page * nusadb_core::PAGE_SIZE + 100] ^= 0x33;
            }
            std::fs::write(&path, bytes).unwrap();
        }
        assert!(engine.purge().is_err());
        assert_eq!(
            engine.dropped.lock().unwrap().len(),
            1,
            "the entry stays queued"
        );
    }

    /// Purge must never settle a stamp minted after its snapshot: such a transaction is neither
    /// in the snapshot's active set nor pinned by any view it holds, so without the id horizon it
    /// would pass vacuously while still running, and the version a concurrent reader needs would
    /// be freed under it (a scan then loses the row).
    #[test]
    fn purge_never_settles_a_stamp_minted_after_its_snapshot() {
        let engine = BtreeEngine::new();
        let level = IsolationLevel::ReadCommitted;
        let setup = engine.begin(level).unwrap();
        let table = engine
            .create_table(
                setup,
                &TableDef {
                    schema: "public".to_owned(),
                    name: "t".to_owned(),
                    columns: vec![ColumnDef {
                        name: "v".to_owned(),
                        ty: ColumnType::Bytes,
                        nullable: false,
                    }],
                },
            )
            .unwrap();
        let tid = engine.insert(setup, table, &[1]).unwrap();
        engine.commit(setup).unwrap();
        let snapshot = engine.purge_snapshot().unwrap(); // nothing running at this instant
        let updater = engine.begin(level).unwrap(); // minted after the snapshot
        engine.update(updater, table, tid, &[2]).unwrap(); // parks [1] in the arena
        let reader = engine.begin(level).unwrap(); // its view still needs [1]
        let stats = engine.purge_with(snapshot).unwrap();
        assert_eq!(
            stats.versions_reclaimed, 0,
            "purge freed a version created after its snapshot"
        );
        engine.commit(updater).unwrap();
        let mut scan = engine.scan(reader, table).unwrap();
        let (_, tuple) = scan
            .try_next()
            .unwrap()
            .expect("the reader's version is still there");
        assert_eq!(tuple.as_ref(), &[1]);
        assert!(scan.try_next().unwrap().is_none());
        engine.commit(reader).unwrap();
    }

    /// While a backup holds its pin, a checkpoint leaves the segments it no longer needs on
    /// disk; the first checkpoint after the pin is released removes them.
    #[test]
    fn a_backup_pin_keeps_replaced_segments_until_it_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        let engine = BtreeEngine::open(&wal).unwrap();
        let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        let table = engine.create_table(txn, &t_def()).unwrap();
        let tid = engine.insert(txn, table, &[0; 400]).unwrap();
        engine.commit(txn).unwrap();
        engine.checkpoint().unwrap();
        let segments = || -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(pages_dir(&wal))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let first = segments();
        // Rewrite the row and checkpoint until the first image's segments are no longer read.
        let rewrite = |n: u8| {
            let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
            engine.update(txn, table, tid, &[n; 400]).unwrap();
            engine.commit(txn).unwrap();
            engine.checkpoint().unwrap();
        };
        *engine.backups.lock().unwrap() += 1;
        let pin = BackupPin(&engine.backups);
        for n in 1..6 {
            rewrite(n);
        }
        let pinned = segments();
        assert!(
            first.iter().all(|name| pinned.contains(name)),
            "a pinned segment was removed: {first:?} -> {pinned:?}"
        );
        drop(pin);
        rewrite(9);
        rewrite(10);
        let after = segments();
        assert!(after.len() < pinned.len(), "{pinned:?} -> {after:?}");
    }

    /// How many tables a purge pass reads the rows of.
    fn swept(engine: &BtreeEngine) -> usize {
        engine.purge().unwrap().tables_swept
    }

    /// A table with `rows` committed rows, purged until clean.
    fn clean_table(
        engine: &BtreeEngine,
        name: &str,
        rows: u32,
    ) -> (TableId, Vec<nusadb_core::Tid>) {
        let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        let def = TableDef {
            name: name.to_owned(),
            ..t_def()
        };
        let table = engine.create_table(txn, &def).unwrap();
        let tids = (0..rows)
            .map(|i| {
                engine
                    .insert(txn, table, format!("row-{i}").as_bytes())
                    .unwrap()
            })
            .collect();
        engine.commit(txn).unwrap();
        assert_eq!(swept(engine), 1, "a new table is swept");
        assert_eq!(swept(engine), 0, "and then left alone");
        (table, tids)
    }

    /// Each kind of row change, committed or rolled back, makes the next pass read the table
    /// again, and the pass after that leaves it alone.
    #[test]
    fn every_row_change_brings_the_purge_sweep_back() {
        let rc = IsolationLevel::ReadCommitted;
        let engine = BtreeEngine::new();
        let (table, tids) = clean_table(&engine, "t", 50);
        let (other, _) = clean_table(&engine, "other", 5);
        let resweep = |what: &str, stats: PurgeStats| {
            assert_eq!(
                stats.tables_swept, 1,
                "{what}: only the changed table is read"
            );
            assert_eq!(swept(&engine), 0, "{what}: clean again");
            stats
        };

        let txn = engine.begin(rc).unwrap();
        engine.insert(txn, table, b"one more").unwrap();
        engine.commit(txn).unwrap();
        resweep("insert", engine.purge().unwrap());

        let txn = engine.begin(rc).unwrap();
        engine
            .insert_batch(txn, table, &[b"a".to_vec(), b"b".to_vec()])
            .unwrap();
        engine.commit(txn).unwrap();
        resweep("insert batch", engine.purge().unwrap());

        let txn = engine.begin(rc).unwrap();
        engine.update(txn, table, tids[0], b"changed").unwrap();
        engine.commit(txn).unwrap();
        let stats = resweep("update", engine.purge().unwrap());
        assert_eq!(stats.versions_reclaimed, 1);

        let txn = engine.begin(rc).unwrap();
        engine.delete(txn, table, tids[1]).unwrap();
        engine.commit(txn).unwrap();
        let stats = resweep("delete", engine.purge().unwrap());
        assert_eq!(stats.rows_removed, 1);

        // Rolled back: the undo steps change rows too. A pass while the transaction is open
        // reads the table (its change bumped it) and, for an update or a delete, finds work
        // left for later, so the table is read again until the rollback settles.
        let txn = engine.begin(rc).unwrap();
        engine.insert(txn, table, b"never").unwrap();
        assert_eq!(swept(&engine), 1);
        engine.rollback(txn).unwrap();
        resweep("rolled-back insert", engine.purge().unwrap());

        let txn = engine.begin(rc).unwrap();
        engine.update(txn, table, tids[2], b"never").unwrap();
        assert_eq!(swept(&engine), 1);
        assert_eq!(swept(&engine), 1, "an open update leaves work for later");
        engine.rollback(txn).unwrap();
        resweep("rolled-back update", engine.purge().unwrap());

        let txn = engine.begin(rc).unwrap();
        engine.delete(txn, table, tids[3]).unwrap();
        assert_eq!(swept(&engine), 1);
        assert_eq!(swept(&engine), 1, "an open delete leaves work for later");
        engine.rollback(txn).unwrap();
        let stats = resweep("rolled-back delete", engine.purge().unwrap());
        assert_eq!(stats.rows_removed, 0);

        let txn = engine.begin(rc).unwrap();
        engine.savepoint(txn, "s").unwrap();
        engine.update(txn, table, tids[4], b"undone").unwrap();
        engine.rollback_to(txn, "s").unwrap();
        engine.commit(txn).unwrap();
        resweep("savepoint rollback", engine.purge().unwrap());

        // The other table was never touched, and every row still reads.
        let txn = engine.begin(rc).unwrap();
        let mut scan = engine.scan(txn, other).unwrap();
        let mut n = 0;
        while scan.try_next().unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 5);
        let mut scan = engine.scan(txn, table).unwrap();
        let mut n = 0;
        while scan.try_next().unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 52, "50 + 1 + 2 inserted, 1 deleted");
        engine.commit(txn).unwrap();
    }

    /// A delete and an update that a long-running snapshot still needs keep the table pending:
    /// every pass reads it again, with no further change, until the snapshot ends and a pass
    /// reclaims both.
    #[test]
    fn a_long_snapshot_keeps_the_table_pending_until_it_is_swept_clean() {
        let rc = IsolationLevel::ReadCommitted;
        let engine = BtreeEngine::new();
        let (table, tids) = clean_table(&engine, "t", 20);
        let reader = engine.begin(IsolationLevel::RepeatableRead).unwrap();
        let mut scan = engine.scan(reader, table).unwrap();
        assert!(scan.try_next().unwrap().is_some());
        drop(scan);
        let txn = engine.begin(rc).unwrap();
        engine.delete(txn, table, tids[0]).unwrap();
        engine.update(txn, table, tids[1], b"newer").unwrap();
        engine.commit(txn).unwrap();
        for _ in 0..3 {
            let stats = engine.purge().unwrap();
            assert_eq!(stats.tables_swept, 1, "still pending");
            assert_eq!(stats.rows_removed, 0, "the reader still sees the row");
            assert_eq!(stats.versions_reclaimed, 0, "and the old version");
        }
        engine.commit(reader).unwrap();
        let stats = engine.purge().unwrap();
        assert_eq!(stats.tables_swept, 1);
        assert_eq!(stats.rows_removed, 1);
        assert!(stats.versions_reclaimed >= 1);
        assert_eq!(swept(&engine), 0, "swept clean");
    }

    /// Rows replayed from the log at open are swept by the first pass, like every table at
    /// open, and replay itself counts as a change.
    #[test]
    fn rows_replayed_at_open_are_swept_by_the_first_pass() {
        let rc = IsolationLevel::ReadCommitted;
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        {
            let engine = BtreeEngine::open(&wal).unwrap();
            let (table, tids) = clean_table(&engine, "t", 30);
            let txn = engine.begin(rc).unwrap();
            engine.delete(txn, table, tids[0]).unwrap();
            engine.commit(txn).unwrap();
        }
        let engine = BtreeEngine::open(&wal).unwrap();
        let cat = engine.catalog.read().unwrap();
        let t = cat.tables.values().next().unwrap();
        assert!(
            t.purge_gen.load(Ordering::Acquire) > 0,
            "replay counts as a change"
        );
        drop(cat);
        assert_eq!(swept(&engine), 1);
        assert_eq!(swept(&engine), 0);
    }

    /// A table `name` with one integer column `v`.
    fn keyed_def(name: &str) -> TableDef {
        TableDef {
            schema: "public".to_owned(),
            name: name.to_owned(),
            columns: vec![ColumnDef {
                name: "v".to_owned(),
                ty: ColumnType::Int,
                nullable: false,
            }],
        }
    }

    /// An index `name` over `v` of `table`.
    fn index_over_v(name: &str, table: TableId, unique: bool, predicate: Option<&str>) -> IndexDef {
        IndexDef {
            name: name.to_owned(),
            table,
            columns: vec!["v".to_owned()],
            key_exprs: Vec::new(),
            predicate: predicate.map(str::to_owned),
            include: Vec::new(),
            kind: IndexKind::BTree,
            unique,
        }
    }

    /// Drop index `id` as releases up to 0.1.0-beta.20 could: without the constraint that holds
    /// it, which keeps naming its id.
    fn drop_index_alone(engine: &BtreeEngine, txn: TxnId, id: IndexId) {
        let mut cat = engine.catalog.write().unwrap();
        let state = cat.indexes.remove(&id.0).unwrap();
        cat.forget_index_name(id.0);
        engine
            .log_op(
                &cat,
                &LoggedOp::DropIndex {
                    txn: txn.0,
                    index: id.0,
                },
            )
            .unwrap();
        drop(cat);
        engine.queue_index_pages(txn.0, &state).unwrap();
        engine
            .push_undo(
                txn.0,
                UndoOp::DroppedIndex {
                    index: id.0,
                    state: Box::new(state),
                },
            )
            .unwrap();
    }

    fn table(engine: &BtreeEngine, name: &str) -> TableId {
        engine.lookup_table(name).unwrap().unwrap().id
    }

    /// A database holding `o (v)`, `p (v PRIMARY KEY)`, `c (v)` with the foreign key `c_fk`
    /// referencing `p`, and `t`, `w`, `x`, `y`, each `(v)` with the key `<table>_pkey` (`w_u`, a
    /// unique constraint, for `w`). The index of each constraint but `p_pkey` was then dropped
    /// alone, as an earlier release could. The foreign key is created last when `fk_last`, else
    /// first. Returns each lost constraint's table, name and index id, in the order created.
    fn constraints_without_their_indexes(
        engine: &BtreeEngine,
        fk_last: bool,
    ) -> Vec<(&'static str, &'static str, IndexId)> {
        let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        for name in ["o", "p", "c", "t", "w", "x", "y"] {
            engine.create_table(txn, &keyed_def(name)).unwrap();
        }
        let v = ["v".to_owned()];
        engine
            .add_unique_constraint(txn, table(engine, "p"), "p_pkey", &v, true, false)
            .unwrap();
        let add_fk = || {
            engine
                .add_foreign_key(
                    txn,
                    &nusadb_core::ForeignKeyDef {
                        name: "c_fk".to_owned(),
                        child_table: table(engine, "c"),
                        child_columns: v.to_vec(),
                        parent_table: table(engine, "p"),
                        parent_columns: Vec::new(),
                        on_delete: FkAction::NoAction,
                        on_update: FkAction::NoAction,
                    },
                )
                .unwrap()
        };
        let mut lost = Vec::new();
        if !fk_last {
            lost.push(("c", "c_fk", add_fk()));
        }
        for (on, name, primary) in [
            ("t", "t_pkey", true),
            ("w", "w_u", false),
            ("x", "x_pkey", true),
            ("y", "y_pkey", true),
        ] {
            let id = engine
                .add_unique_constraint(txn, table(engine, on), name, &v, primary, false)
                .unwrap();
            lost.push((on, name, id));
        }
        if fk_last {
            lost.push(("c", "c_fk", add_fk()));
        }
        for (_, _, id) in &lost {
            drop_index_alone(engine, txn, *id);
        }
        engine.commit(txn).unwrap();
        lost
    }

    /// The engine at `wal`, checkpointed.
    fn engine_opened_after_checkpoint(wal: &Path) -> BtreeEngine {
        let engine = BtreeEngine::open(wal).unwrap();
        engine.checkpoint().unwrap();
        engine
    }

    /// An index id a constraint or foreign key still names is never handed out again, after a
    /// restart that replays the log and after one that opens a checkpoint image, also when the
    /// index an earlier release dropped held the highest id (a key's or a foreign key's).
    #[test]
    fn an_index_id_a_constraint_still_names_is_not_handed_out_again() {
        for fk_last in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let wal = dir.path().join("btree.wal");
            let lost =
                constraints_without_their_indexes(&BtreeEngine::open(&wal).unwrap(), fk_last);
            let highest = lost.iter().map(|(_, _, id)| id.0).max().unwrap();
            for checkpoint in [false, true] {
                if checkpoint {
                    drop(engine_opened_after_checkpoint(&wal));
                }
                let engine = BtreeEngine::open(&wal).unwrap();
                assert_eq!(engine.catalog.read().unwrap().next_index_id, highest + 1);
                let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
                let fresh = engine
                    .create_index(txn, &index_over_v("o_v", table(&engine, "o"), true, None))
                    .unwrap();
                assert_eq!(fresh.0, highest + 1, "fk_last {fk_last}");
                engine.rollback(txn).unwrap();
            }
        }
    }

    /// The index each constraint of table `name` reports.
    fn reported(engine: &BtreeEngine, name: &str) -> Vec<(String, Option<IndexId>)> {
        engine
            .list_constraints(table(engine, name))
            .unwrap()
            .into_iter()
            .map(|c| (c.name, c.index))
            .collect()
    }

    /// A unique index under a key's name, on the key's table, that an earlier release gave the id
    /// of the key's dropped index is not the key's when it is over other columns: the key reports
    /// no index, and the index checks its own column, not the key's.
    #[test]
    fn a_namesake_over_other_columns_is_not_the_keys_index() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        let id = {
            let engine = BtreeEngine::open(&wal).unwrap();
            let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
            let mut def = keyed_def("t");
            def.columns.push(ColumnDef {
                name: "w".to_owned(),
                ty: ColumnType::Int,
                nullable: false,
            });
            engine.create_table(txn, &def).unwrap();
            let on = table(&engine, "t");
            let key = engine
                .add_unique_constraint(txn, on, "t_pkey", &["v".to_owned()], true, false)
                .unwrap();
            drop_index_alone(&engine, txn, key);
            // As an earlier release re-derived the counter from the live indexes.
            engine.catalog.write().unwrap().next_index_id = key.0;
            let mut over_w = index_over_v("t_pkey", on, true, None);
            over_w.columns = vec!["w".to_owned()];
            assert_eq!(engine.create_index(txn, &over_w).unwrap(), key);
            engine.commit(txn).unwrap();
            key
        };
        for checkpoint in [false, true] {
            if checkpoint {
                drop(engine_opened_after_checkpoint(&wal));
            }
            let engine = BtreeEngine::open(&wal).unwrap();
            assert_eq!(reported(&engine, "t"), vec![("t_pkey".to_owned(), None)]);
            let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
            // The index is not the key's, so it may be dropped on its own.
            engine.drop_index(txn, id).unwrap();
            engine.rollback(txn).unwrap();
        }
    }

    /// In a database where an earlier release gave the id of a dropped constraint index to an
    /// index created since, that index is not the constraint's (a unique index of another table, a
    /// partial unique one under the key's name, one under another name, a non-unique one under the
    /// key's name, one under the key's name on another table): the constraint reports no index,
    /// the index is not refused alone, dropping the constraint leaves it in place, and a unique
    /// one checks its own key.
    #[test]
    fn an_index_that_took_a_lost_id_is_not_the_constraints() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        let taken = {
            let engine = BtreeEngine::open(&wal).unwrap();
            let lost = constraints_without_their_indexes(&engine, false);
            let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
            let mut taken = Vec::new();
            for ((_, _, id), (name, on, unique, predicate)) in lost.iter().zip([
                ("o_u", "o", true, None),
                ("t_pkey", "t", true, Some("v > 100")),
                ("w_x", "w", true, None),
                ("x_pkey", "x", false, None),
                ("y_pkey", "o", true, None),
            ]) {
                // As an earlier release re-derived the counter from the live indexes.
                engine.catalog.write().unwrap().next_index_id = id.0;
                let def = index_over_v(name, table(&engine, on), unique, predicate);
                assert_eq!(engine.create_index(txn, &def).unwrap(), *id);
                taken.push((name, on, unique, *id));
            }
            engine.commit(txn).unwrap();
            let lost: Vec<_> = lost.into_iter().map(|(on, name, _)| (on, name)).collect();
            (lost, taken)
        };
        let (lost, taken) = taken;
        for checkpoint in [false, true] {
            if checkpoint {
                drop(engine_opened_after_checkpoint(&wal));
            }
            let engine = BtreeEngine::open(&wal).unwrap();
            for (on, constraint) in &lost {
                assert_eq!(
                    reported(&engine, on),
                    vec![((*constraint).to_owned(), None)]
                );
            }
            let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
            for (name, on, unique, id) in &taken {
                if *unique {
                    let on = table(&engine, on);
                    let one = engine.insert(txn, on, &[1]).unwrap();
                    let two = engine.insert(txn, on, &[2]).unwrap();
                    let key = format!("{name}-key");
                    engine.index_insert(txn, *id, key.as_bytes(), one).unwrap();
                    let refused = engine
                        .index_insert(txn, *id, key.as_bytes(), two)
                        .unwrap_err();
                    assert!(refused.to_string().contains(name), "{refused}");
                }
            }
            for (on, constraint) in &lost {
                engine
                    .drop_constraint(txn, table(&engine, on), constraint)
                    .unwrap();
            }
            for (name, _, _, id) in &taken {
                assert_eq!(engine.lookup_index(name).unwrap(), Some(*id), "{name}");
            }
            engine.rollback(txn).unwrap();
            let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
            for (_, _, _, id) in &taken {
                engine.drop_index(txn, *id).unwrap();
            }
            engine.rollback(txn).unwrap();
        }
    }
}
