//! Execute a [`PhysicalPlan`] against a [`StorageEngine`].
//!
//! This is the first-iteration executor: materialize-based and row-at-a-time.
//! It is deliberately *not* the vectorized 1024-row batch + SIMD AVX2 design
//! that [`crate::BATCH_SIZE`] points at — that is an explicit perf follow-up
//! once correctness is locked in. Statements run inside an auto-committed
//! transaction the executor opens itself; an error during execution rolls
//! back.
//!
//! The operators live in per-concern submodules (ADR 007: `ddl`, `dml`, `ops`, `scan`); they call
//! each other and the dispatch/format helpers in this file through a glob re-export.
#![allow(clippy::wildcard_imports)]

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use nusadb_core::{
    AlterOp, ColumnDef, ColumnType, IsolationLevel, StorageEngine, TableDef, TableSchema,
    TableStats, Tid, TxnId,
};

use crate::ast;
use crate::error::Error;
use crate::planner::{
    AggregateCall, AlterColumnOp, AlterSequencePlan, AlterTablePlan, AnalyzePlan, Assignment,
    ConflictArbiter, CreateIndexPlan, CreatePlainViewPlan, CreateSchemaPlan, CreateSequencePlan,
    CreateTablePlan, DeletePlan, DropIndexPlan, DropSchemaPlan, DropSequencePlan, DropTablePlan,
    DropViewPlan, FrameBound, HashKey, InsertPlan, InsertSource, OnConflictPlan, OrderByKey,
    OrderedSetKey, PhysicalCreateTableAs, PhysicalMaterializedView, PhysicalOperator, PhysicalPlan,
    PhysicalRecursiveCte, PhysicalSetOp, SetOpTree, TruncateCascadePlan, TxnCharacteristics,
    TypedExpr, UpdatePlan, WindowExpr, WindowFrame,
};

mod clock;
pub mod cost;
mod crypto;
pub mod eval;
pub mod in_set;
mod rng;
pub mod row;
mod session_ctx;
pub mod temp_schemas;
pub mod tracked_tables;
mod uuid;

/// The pinned session's temporary schema (`nusadb_temp_<id>`), or `None` if no session identity is
/// pinned. Exposed for the analyzer's default [`Catalog::temp_schema`](crate::Catalog::temp_schema)
/// so an unqualified name resolves temp-first; the `session_ctx` module stays private to the executor.
pub(crate) fn current_temp_schema() -> Option<String> {
    session_ctx::current_temp_schema()
}
pub use clock::{pin_transaction_start, wall_clock_micros};
pub use describe::{ColumnOrigin, plan_column_origins};
pub use function::{ListedSignature, signature_display};
pub use function::{role_schema, routine_key, routine_search_path};
pub use procedure::lookup_procedure_def;
pub use session_ctx::{
    SessionWrite, canonical_setting_value, canonicalize_bool_setting, check_settable_parameter,
    check_showable_parameter, take_session_writes, unset_parameter_value,
};
pub use session_ctx::{pin_statement_timezone, stamp_transaction_start, statement_tz_offset_secs};

/// Release every advisory lock held by a session, by its `session_token`.
///
/// The token is the session's unique temporary-schema name. Called when a connection ends, so a
/// client's advisory locks never outlive it; safe to call for a session that holds none.
pub fn release_advisory_locks(session_token: &str) {
    advisory::unlock_all(session_token);
    let _ = crate::retry::take_lasting_effect(session_token);
}
pub use legacy_records::record_legacy_routines;
pub use trigger::view_has_instead_of_trigger;

/// The pinned session's canonical `timezone` setting, if one is set — wrapped like
/// [`current_temp_schema`] so the `session_ctx` module stays private to the executor.
pub(crate) fn current_timezone_setting() -> Option<String> {
    session_ctx::current_timezone_setting()
}

/// Validate a `SET client_min_messages` value and return the canonical (lowercase) level.
///
/// The level set is the reference engine's: `debug5`..`debug1` (bare `debug` = `debug2`), `log`,
/// `notice`, `warning`, `error` — case-insensitive. The engine sends no sub-error messages, so
/// every threshold is trivially honoured; validating here keeps a typo loud instead of stored.
/// Shared by the embedded session and the wire server so the two cannot drift.
///
/// # Errors
/// `22023` for a value outside the level set.
pub fn canonicalize_client_min_messages(value: &str) -> Result<String, Error> {
    let folded = value.to_ascii_lowercase();
    let canonical = match folded.as_str() {
        // A bare `debug` is the reference engine's alias for `debug2`.
        "debug" => "debug2".to_owned(),
        "debug5" | "debug4" | "debug3" | "debug2" | "debug1" | "log" | "notice" | "warning"
        | "error" => folded,
        _ => {
            return Err(Error::Coded {
                message: format!(
                    "invalid value for parameter \"client_min_messages\": \"{value}\""
                ),
                sqlstate: "22023", // invalid_parameter_value
            });
        },
    };
    Ok(canonical)
}

/// Validate a `SET timezone` / `SET TIME ZONE` value and return the canonical form to store.
///
/// The canonical form is exactly what `SHOW timezone` then reports and what the zone-dependent
/// temporal paths parse back. Shared by the embedded session and the wire server so the two
/// cannot drift.
///
/// # Errors
/// `0A000` for an IANA-style region name (this engine carries no time-zone database) and `22023`
/// for a value that names no zone at all.
pub fn canonicalize_timezone_setting(value: &str) -> Result<String, Error> {
    match crate::temporal::parse_session_timezone(value) {
        Ok((canonical, _)) => Ok(canonical),
        Err(crate::temporal::SessionZoneError::NeedsTzDatabase) => {
            Err(Error::Unsupported(format!(
                "time zone \"{value}\" is a region name, which needs a time-zone database this \
                 engine does not carry; supported: UTC, GMT, and fixed offsets (e.g. '+07', \
                 '-05:30', or a numeric hour count)"
            )))
        },
        Err(crate::temporal::SessionZoneError::Invalid) => Err(Error::Coded {
            message: format!("invalid value for parameter \"TimeZone\": \"{value}\""),
            sqlstate: "22023", // invalid_parameter_value
        }),
    }
}
mod stats;

// Operator submodules (ADR 007), glob-re-exported below. agg/join remain stubs whose operators
// currently live in `ops` (a follow-up may hoist them into their own files).
mod advisory;
pub mod agg;
pub(crate) mod coldefault;
pub use char_canon::{LegacyNote, note_legacy_char_indexes, reindex_each_table};
pub use seqcatalog::{
    SettledSequences, note_legacy_sequences, note_legacy_sequences_among, settle_unowned_sequences,
};

/// The key a B-tree index over the text columns `values` files a row under, for the catalogs kept
/// outside this module.
pub(crate) fn catalog_index_key(values: &[ast::Value]) -> Result<Vec<u8>, Error> {
    index_key::encode_index_key(values)
}

/// The refusal of `REINDEX DATABASE` / `REINDEX SCHEMA` inside a transaction block: it commits
/// table by table.
#[must_use]
pub fn reindex_in_block() -> Error {
    Error::Coded {
        message: "REINDEX DATABASE and REINDEX SCHEMA cannot run inside a transaction block"
            .to_owned(),
        sqlstate: "25001",
    }
}
pub use coldefault::{AmbiguousDefault, DefaultRepair, repair_misfiled_column_defaults};
mod alter_owner;
pub(crate) mod ambiguous_keys;
mod char_canon;
mod column_deps;
mod comment;
mod dcl;
mod ddl;
pub mod deferred;
mod describe;
mod dml;
mod dml_join;
mod drop_deps;
mod exclusion;
mod fk_set_columns;
mod function;
mod global_unique;
mod index_key;
mod inheritance;
mod instrument;
mod ivm;
mod legacy_records;
mod routine_deps;
mod vouched;
pub use ivm::{SettledViews, settle_incremental_views};
pub use matview_tables::{SettledMatviews, settle_materialized_views};
pub mod join;
mod lock_skip;
mod matview_tables;
mod move_skip;
mod object_schema;
pub mod ops;
mod ownership;
mod partition;
mod partition_index;
mod procedure;
pub mod read_only;
mod recursive;
mod rename;
pub mod scan;
mod script;
mod seq_identity;
mod seqcatalog;
mod spill_grouping;
mod spill_setop;
mod spill_sort;
mod spill_window;
mod temp_leftovers;
mod trigger;
mod unique_index;
// Spill-to-disk subsystem: a bounded memory budget, then temp-file runs for the operators that
// would otherwise hold their whole input.
mod spill;
// Pull-based streaming for the linear pipeline.
mod index_defs;
mod info_access;
mod info_columns;
mod info_privileges;
mod info_rules;
mod keyed_join;
mod stable_bounds;
mod stream;
mod system_catalogs;
use agg::*;
pub use ambiguous_keys::{AmbiguousKeys, note_ambiguous_keys};
use ddl::*;
pub use ddl::{
    OrphanedSchemaObject, drop_schema_cascade, drop_temp_schema, orphaned_schema_objects,
    reserved_prefix_schemas, session_temp_schema_name,
};
use dml::*;
use join::*;
use ops::*;
pub use routine_deps::{SyncedDependencies, sync_routine_dependencies};
use scan::*;
pub use temp_leftovers::{DeadTemporarySchemas, purge_dead_temporary_schemas};

pub use eval::set_max_value_bytes;
pub use function::{
    lookup_function_definition, lookup_function_definition_in, resolve_function_definition,
};
pub use ops::{
    maintenance_work_mem, parse_work_mem, set_maintenance_work_mem, set_work_mem, work_mem,
};
pub use row::Row;
pub(crate) use spill::enter_statement;
pub use spill::{
    SpillConfig, held_by_statements, set_memory_shares, set_spill_config, set_spill_encryption,
    set_spill_limit, set_stages_share, spilled_bytes,
};

/// Whether spill-to-disk is configured for this process. Crate-visible so the vectorized
/// group-by routing can defer to the row path's bounded-memory sort-based group-by whenever spill
/// is on instead of holding O(groups) state past the budget.
pub(crate) fn spill_is_configured() -> bool {
    spill::spill_config().is_some()
}

/// Which statement produced a [`ExecutionResult::Rows`] result set.
///
/// This drives the command tag the wire emits: a plain `SELECT` reports `SELECT N`, while an
/// `INSERT`/`UPDATE`/`DELETE ... RETURNING` reports its own affected-row count (`INSERT N`,
/// `UPDATE N`, `DELETE N`) rather than swallowing it as a bare `SELECT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowsCommand {
    /// A `SELECT` (or any read-only projection): the tag is `SELECT N`.
    Select,
    /// An `INSERT ... RETURNING`: the tag is `INSERT N`.
    Insert,
    /// An `UPDATE ... RETURNING`: the tag is `UPDATE N`.
    Update,
    /// A `DELETE ... RETURNING`: the tag is `DELETE N`.
    Delete,
    /// A `FETCH` from a cursor: the tag is `FETCH N`.
    Fetch,
}

/// The outcome of executing a single SQL statement.
#[derive(Debug)]
pub enum ExecutionResult {
    /// `CREATE TABLE` — the new (or existing-if-`IF NOT EXISTS`) table id.
    ///
    /// Tables only. Every other kind of object has its own variant, because the wire reports the
    /// variant as the statement's command tag and a client reads that tag to learn what happened;
    /// five kinds used to share this one and every one of them announced itself as `CREATE TABLE`.
    Created(nusadb_core::TableId),
    /// `DROP TABLE` succeeded (or `IF EXISTS` made it a no-op). Tables only — see [`Created`](Self::Created).
    Dropped,
    /// `CREATE VIEW` succeeded (or `OR REPLACE`/`IF NOT EXISTS` made it a replace/no-op).
    ViewCreated,
    /// `DROP VIEW` succeeded (or `IF EXISTS` made it a no-op).
    ViewDropped,
    /// `CREATE POLICY` succeeded.
    PolicyCreated,
    /// `DROP POLICY` succeeded (or `IF EXISTS` made it a no-op).
    PolicyDropped,
    /// `ALTER POLICY` succeeded: a rename, or a change of its roles or expressions.
    PolicyAltered,
    /// `CREATE TYPE` succeeded — either the `AS ENUM` or the `AS (...)` composite form.
    TypeCreated,
    /// `DROP TYPE` succeeded (or `IF EXISTS` made it a no-op).
    TypeDropped,
    /// `CREATE DOMAIN` succeeded.
    DomainCreated,
    /// `DROP DOMAIN` succeeded (or `IF EXISTS` made it a no-op).
    DomainDropped,
    /// `ALTER TABLE` succeeded (or an `IF [NOT] EXISTS` guard made it a no-op).
    Altered,
    /// `INSERT` — the number of rows written.
    Inserted(usize),
    /// `UPDATE` — the number of rows matched by the predicate and updated.
    Updated(usize),
    /// `DELETE` — the number of rows matched by the predicate and removed.
    Deleted(usize),
    /// `TRUNCATE` completed (whichever internal path emptied the tables).
    Truncated,
    /// `MERGE` — the number of source rows that drove an applied `WHEN` action.
    Merged(usize),
    /// `SELECT` — projected output rows and their column names. Also the result of an
    /// `INSERT`/`UPDATE`/`DELETE ... RETURNING`, distinguished by `command` so the wire layer emits
    /// the affected-row count in the command tag instead of `SELECT N`.
    Rows {
        /// Names of the output columns, in order.
        columns: Vec<String>,
        /// One row per output tuple, each with `columns.len()` entries.
        rows: Vec<Row>,
        /// The statement kind behind these rows, driving the command tag.
        command: RowsCommand,
    },
    /// `BEGIN` — an explicit transaction is now active in the session.
    TransactionBegun,
    /// `COMMIT` — the active transaction was committed.
    TransactionCommitted,
    /// `ROLLBACK` — the active transaction was rolled back.
    TransactionRolledBack,
    /// `PREPARE TRANSACTION`: the active transaction is prepared and the session left it.
    TransactionPrepared,
    /// `COMMIT PREPARED`: a prepared transaction was committed.
    PreparedCommitted,
    /// `ROLLBACK PREPARED`: a prepared transaction was rolled back.
    PreparedRolledBack,
    /// `SET TRANSACTION` — the session's default transaction characteristics were updated.
    TransactionCharacteristicsSet,
    /// `SET` / `RESET` — a session variable was set or reset.
    VariableSet,
    /// `SAVEPOINT` — a savepoint was established in the active transaction.
    SavepointCreated,
    /// `ROLLBACK TO SAVEPOINT` — the active transaction was rolled back to a savepoint.
    RolledBackToSavepoint,
    /// `RELEASE SAVEPOINT` — a savepoint was released from the active transaction.
    SavepointReleased,
    /// `SET CONSTRAINTS`: the transaction's constraint timing was set (and, for `IMMEDIATE`, what
    /// it had queued was checked).
    ConstraintsSet,
    /// `VACUUM` — the number of dead row versions reclaimed.
    Vacuumed(usize),
    /// `REINDEX` — accepted as a no-op (NusaDB's B-tree indexes are always consistent).
    Reindexed,
    /// `CLUSTER` — accepted as a no-op (NusaDB has no user-visible physical row order).
    Clustered,
    /// A `CHECKPOINT` completed: the log was folded into an image and truncated.
    CheckpointDone,
    /// `ANALYZE` — statistics recomputed for the given number of columns.
    Analyzed {
        /// Table whose statistics were recomputed.
        table: String,
        /// Number of columns analyzed.
        columns: usize,
    },
    /// Bare `ANALYZE` (no table) — statistics recomputed for every user table.
    AnalyzedAll {
        /// Number of user tables analyzed.
        tables: usize,
    },
    /// `COMMENT ON` — the target was resolved and the statement accepted.
    Commented,
    /// `ALTER VIEW ... SET | RESET (...)`: the view's options were changed.
    ViewAltered,
    /// `LOCK TABLE` — the requested table locks were acquired.
    TableLocked,
    /// `PREPARE` — a prepared statement was stored in the session.
    Prepared,
    /// `DEALLOCATE` — one or all prepared statements were discarded.
    Deallocated,
    /// `DECLARE ... CURSOR` — a cursor was opened in the session.
    CursorDeclared,
    /// `CLOSE` — one or all cursors were discarded.
    CursorClosed,
    /// `MOVE`: a cursor was repositioned. Carries the number of rows a `FETCH` with the same
    /// direction would have returned.
    CursorMoved(usize),
    /// `CREATE SCHEMA` succeeded (or `IF NOT EXISTS` made it a no-op).
    SchemaCreated,
    /// `DROP SCHEMA` succeeded (or `IF EXISTS` made it a no-op).
    SchemaDropped,
    /// `CREATE DATABASE` accepted — a single-database compatibility no-op (NusaDB is one database
    /// per data directory).
    DatabaseCreated,
    /// `ALTER DATABASE` accepted — a single-database compatibility no-op.
    DatabaseAltered,
    /// `DROP DATABASE` dropped every table in the single database (backing each up first unless
    /// `FIX DROP DATABASE` skipped the backup).
    DatabaseDropped,
    /// `CREATE EXTENSION` was accepted as a no-op (NusaDB has no extension system).
    ExtensionCreated,
    /// `CREATE SEQUENCE` succeeded (or `IF NOT EXISTS` made it a no-op).
    SequenceCreated,
    /// `ALTER SEQUENCE` succeeded (or `IF EXISTS` made it a no-op).
    SequenceAltered,
    /// `ALTER <kind> ... OWNER TO` succeeded (or `IF EXISTS` made it a no-op).
    OwnerChanged(ast::OwnedKind),
    /// `ALTER <kind> name RENAME TO new_name` renamed a view, or renamed a table through `ALTER
    /// INDEX` or `ALTER MATERIALIZED VIEW` (or `IF EXISTS` made it a no-op). A table renamed with
    /// `ALTER TABLE` reports [`Self::Altered`].
    RelationRenamed(ast::RenamedAs),
    /// `DROP SEQUENCE` succeeded (or `IF EXISTS` made it a no-op).
    SequenceDropped,
    /// `CREATE INDEX` succeeded (or `IF NOT EXISTS` made it a no-op).
    IndexCreated,
    /// `DROP INDEX` succeeded (or `IF EXISTS` made it a no-op).
    IndexDropped,
    /// `CREATE TRIGGER` succeeded (or `OR REPLACE` replaced an existing one).
    TriggerCreated,
    /// `DROP TRIGGER` succeeded (or `IF EXISTS` made it a no-op).
    TriggerDropped,
    /// `ALTER TRIGGER ... RENAME TO` succeeded.
    TriggerAltered,
    /// `CREATE PROCEDURE` succeeded (or `OR REPLACE` replaced an existing one).
    ProcedureCreated,
    /// `DROP PROCEDURE` succeeded (or `IF EXISTS` made it a no-op).
    ProcedureDropped,
    /// `CALL` ran a stored procedure to completion.
    ProcedureCalled,
    /// `CREATE FUNCTION` succeeded (or `OR REPLACE` replaced an existing one).
    FunctionCreated,
    /// `DROP FUNCTION` succeeded (or `IF EXISTS` made it a no-op).
    FunctionDropped,
    /// `CREATE MATERIALIZED VIEW` succeeded (or `IF NOT EXISTS` made it a no-op) — its backing table
    /// was populated from the defining query.
    MaterializedViewCreated,
    /// `REFRESH MATERIALIZED VIEW` recomputed the view — the number of rows the backing table now
    /// holds.
    MaterializedViewRefreshed(usize),
    /// `DROP MATERIALIZED VIEW` dropped the view's backing table. It is distinct from a plain
    /// `DROP VIEW` so the command tag reports the right object. The parser maps both forms to one
    /// statement, so they are separated at execution by whether a backing table exists.
    MaterializedViewDropped,
    /// `GRANT` — privileges or role membership were recorded.
    Granted,
    /// `REVOKE` — privileges or role membership were withdrawn.
    Revoked,
    /// `CREATE ROLE` / `CREATE USER` succeeded (or `IF NOT EXISTS` made it a no-op).
    RoleCreated,
    /// `DROP ROLE` / `DROP USER` succeeded (or `IF EXISTS` made it a no-op).
    RoleDropped,
    /// `ALTER ROLE` succeeded.
    RoleAltered,
    /// `SET ROLE` / `RESET ROLE` — the role the session runs as, or `None` to return to the role it
    /// logged in as. The session layer applies this; the executor only reports the decision, since
    /// the role outlives the statement's transaction.
    RoleSet(Option<String>),
}

/// A push-based receiver for a streamed statement's output.
///
/// [`Session::execute_streaming`] drives this instead of collecting a `Vec<Row>`: [`columns`] is
/// called exactly once (before any row) for a row-producing statement, then [`row`] is called once
/// per output row **as it is produced**. A `SELECT` whose top operator is linear (scan/filter/
/// project/limit) is delivered one row at a time, so the executor never holds the whole result at
/// once; a blocking top operator (sort/aggregate/distinct/set-op) still materializes once internally
/// (spilling under `work_mem`) but is drained into the sink without a second copy.
///
/// A sink that fails (e.g. a wire-layer write error) aborts the statement: the error propagates and,
/// in auto-commit, rolls the implicit transaction back.
///
/// [`columns`]: RowSink::columns
/// [`row`]: RowSink::row
pub trait RowSink {
    /// Announce the output column names. Called once, before the first [`row`](RowSink::row), for a
    /// row-producing statement only.
    ///
    /// # Errors
    /// Any sink-side error (propagated to abort the statement).
    fn columns(&mut self, columns: &[String]) -> Result<(), Error>;

    /// Whether the sink reports where each output column comes from: when it does, the statement
    /// announces its columns through [`columns_described`](RowSink::columns_described), which costs
    /// a catalog read. Default `false`.
    fn wants_origins(&self) -> bool {
        false
    }

    /// Announce the output columns with their types and their sources ([`ColumnOrigin`]), when
    /// [`wants_origins`](RowSink::wants_origins) says so. `origins` lines up with `names`; the
    /// default ignores it and delegates to [`columns_typed`](RowSink::columns_typed).
    ///
    /// # Errors
    /// Any sink-side error (propagated to abort the statement).
    fn columns_described(
        &mut self,
        names: &[String],
        types: &[ColumnType],
        origins: &[Option<ColumnOrigin>],
    ) -> Result<(), Error> {
        let _ = origins;
        self.columns_typed(names, types)
    }

    /// Announce the output columns **with their resolved types**. `names` and `types` line
    /// up element-for-element (`types` from [`describe_column_types`]). The default ignores the types
    /// and delegates to [`columns`](RowSink::columns), so a names-only sink keeps working; a typed
    /// sink (e.g. the wire server at protocol `minor >= 1`) overrides this to emit the per-column type
    /// tags. Called once, before the first [`row`](RowSink::row), in place of `columns`.
    ///
    /// # Errors
    /// Any sink-side error (propagated to abort the statement).
    fn columns_typed(&mut self, names: &[String], _types: &[ColumnType]) -> Result<(), Error> {
        self.columns(names)
    }

    /// Receive one output row.
    ///
    /// # Errors
    /// Any sink-side error (propagated to abort the statement).
    fn row(&mut self, row: &[ast::Value]) -> Result<(), Error>;
}

/// The outcome of [`Session::execute_streaming`].
#[derive(Debug)]
pub enum StreamOutcome {
    /// A row-producing statement: the output column names and the number of rows delivered to the
    /// sink (the rows themselves went to the sink, not here).
    Rows {
        /// Output column names, as also passed to [`RowSink::columns`].
        columns: Vec<String>,
        /// How many rows were delivered to the sink.
        count: usize,
        /// The statement kind behind these rows, so the command tag reports an
        /// `INSERT`/`UPDATE`/`DELETE ... RETURNING` as its DML action rather than a bare `SELECT`.
        command: RowsCommand,
    },
    /// A non-row statement (DDL/DML/transaction control): its ordinary [`ExecutionResult`], so a
    /// caller can derive the same command tag it would from [`Session::execute`].
    Other(ExecutionResult),
}

/// Run a [`PhysicalPlan`] against `engine`, returning what happened.
///
/// One-shot convenience: equivalent to creating a [`Session`] and executing a
/// single plan in it. Explicit transaction-control plans
/// (`BEGIN`/`COMMIT`/`ROLLBACK`) are rejected here — they only make sense
/// across multiple statements, so a [`Session`] is required.
pub fn execute(plan: PhysicalPlan, engine: &dyn StorageEngine) -> Result<ExecutionResult, Error> {
    match plan {
        PhysicalPlan::BeginTransaction(_)
        | PhysicalPlan::Commit { .. }
        | PhysicalPlan::Rollback { .. }
        | PhysicalPlan::PrepareTransaction(_)
        | PhysicalPlan::CommitPrepared(_)
        | PhysicalPlan::RollbackPrepared(_)
        | PhysicalPlan::SetTransaction(_)
        | PhysicalPlan::SetSessionCharacteristics(_) => Err(Error::Internal(
            "transaction-control plan reached an entry point with no session".to_owned(),
        )),
        other => Session::new(engine).execute(other),
    }
}

/// How many sweeps in a row one table's `ANALYZE` gives way to a checkpoint before the next one
/// runs to its end: a table too large to read between two checkpoints is still analyzed, at the
/// cost of one defeated pause.
const MAX_TIMES_GIVEN_WAY: u32 = 3;

/// What [`auto_analyze_stale_tables_in`] remembers from one sweep to the next for one engine.
///
/// It counts how many sweeps in a row each table's read gave way to a checkpoint. A scheduler
/// keeps one per engine, since table ids are only unique within one.
#[derive(Debug, Default)]
pub struct AutoAnalyzeSweep {
    given_way: HashMap<u64, u32>,
}

/// Auto-analyze policy: keep the planner's statistics fresh without a manual
/// `ANALYZE`.
///
/// Runs `ANALYZE` on every table whose write churn since its last analyze has crossed the
/// scale-factor threshold `base + scale * approx_row_count`, and returns the names of the tables
/// it analysed, so the planner's histogram/MCV statistics never go stale on a live database.
///
/// Designed to run **off the query path** — e.g. from a background scheduler — so a client query is
/// never blocked or perturbed: each `ANALYZE` runs in its own autocommitted transaction, and a
/// failure on one table is logged and skipped so a single bad table never stalls the sweep. It is a
/// planning hint only; it never changes query *results*, only how well they are planned.
///
/// It also keeps out of a checkpoint's way. A checkpoint waits for every running transaction,
/// so each table is read in one short transaction and its statistics, which take seconds to
/// compute for a large table, are computed with none open and stored in a second one. While the
/// engine holds new transactions back for a checkpoint
/// ([`StorageEngine::admission_paused`]) the sweep starts no table, and a read already under way
/// stops at its next row and ends the sweep; the table is analyzed at the next sweep. After
/// three sweeps in a row that stopped on one table, its next read runs to its end, so a table too
/// large to read between two checkpoints still gets statistics.
///
/// This form remembers nothing between calls, so a table whose read always gives way is never
/// forced through; a scheduler calls [`auto_analyze_stale_tables_in`] with one
/// [`AutoAnalyzeSweep`] per engine instead.
///
/// # Errors
/// Propagates a failure to enumerate the tables or read one's churn/row-count (engine-lock poison —
/// the whole sweep is moot); an individual table's `ANALYZE` failure is skipped, not propagated.
pub fn auto_analyze_stale_tables(
    engine: &dyn StorageEngine,
    scale: f64,
    base: u64,
) -> Result<Vec<String>, Error> {
    auto_analyze_stale_tables_in(engine, scale, base, &mut AutoAnalyzeSweep::default())
}

/// [`auto_analyze_stale_tables`] with memory between calls on the same engine.
///
/// `sweep` carries how often each table gave way to a checkpoint, so that after three sweeps in a
/// row that gave way on one table its next read runs to its end. That forced read can still
/// outlive one checkpoint pause, at most once per four sweeps of such a table.
///
/// # Errors
/// As [`auto_analyze_stale_tables`].
pub fn auto_analyze_stale_tables_in(
    engine: &dyn StorageEngine,
    scale: f64,
    base: u64,
    sweep: &mut AutoAnalyzeSweep,
) -> Result<Vec<String>, Error> {
    let mut analysed = Vec::new();
    let mut seen = Vec::new();
    let mut complete = true;
    for name in engine.list_tables()? {
        let Some(table) = engine.lookup_table(&name)? else {
            continue;
        };
        seen.push(table.id.0);
        let churn = engine.churn_since_analyze(table.id)?;
        if churn == 0 {
            continue; // untouched since the last analyze — nothing to refresh
        }
        let rows = engine.approx_row_count(table.id)?;
        // The scale-factor churn formula: analyze once churn passes `base + scale * row_count`.
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "the auto-analyze threshold is an approximate heuristic; `scale` and `rows` are \
                      non-negative and precision loss on a billion-row table never changes the \
                      cross-the-threshold decision"
        )]
        let limit = base.saturating_add((scale * rows as f64) as u64);
        if churn < limit {
            continue;
        }
        // A checkpoint is waiting for the running transactions: start none.
        if engine.admission_paused() {
            complete = false;
            break;
        }
        // Refresh off any query, in two short transactions around the statistics work.
        let columns = (0..table.columns.len()).collect();
        let plan = AnalyzePlan { table, columns };
        let table_id = plan.table.id.0;
        let gives_way = sweep.given_way.get(&table_id).copied().unwrap_or(0) < MAX_TIMES_GIVEN_WAY;
        match ddl::sweep_analyze(&plan, engine, gives_way) {
            Ok(ddl::SweepAnalyze::Analyzed) => {
                sweep.given_way.remove(&table_id);
                analysed.push(name);
            },
            Ok(ddl::SweepAnalyze::GaveWay) => {
                *sweep.given_way.entry(table_id).or_default() += 1;
                tracing::debug!(table = %name, "auto-analyze gave way to a checkpoint");
                complete = false;
                break;
            },
            Ok(ddl::SweepAnalyze::Changed) => {
                tracing::debug!(table = %name, "auto-analyze skipped a table changed meanwhile");
            },
            Err(e) => {
                tracing::warn!(table = %name, error = %e, "auto-analyze skipped a table");
            },
        }
    }
    // A sweep that saw every table forgets the ones gone since.
    if complete {
        sweep.given_way.retain(|table, _| seen.contains(table));
    }
    Ok(analysed)
}

/// `COPY <table> FROM STDIN` within a caller-owned transaction — no `begin`/`commit`/`rollback`.
///
/// The wire server uses this so the access check it must raise for COPY (which never reaches the
/// analyzer) runs in the **same** transaction as the load, closing the window between checking and
/// transferring. Plain callers use [`copy_from`], which owns the transaction.
///
/// # Errors
/// Propagates parse, type, and constraint errors. The caller owns rollback on error.
pub fn copy_from_in(
    engine: &dyn StorageEngine,
    copy: &ast::Copy,
    data: &str,
    txn: nusadb_core::TxnId,
) -> Result<usize, Error> {
    run_copy_from(copy, data.as_bytes(), engine, txn)
}

/// [`copy_from_in`] over raw payload bytes, for any format. A binary `COPY` is read as its binary
/// stream; a text or CSV payload must be valid UTF-8.
///
/// # Errors
/// As [`copy_from_in`], plus `22P04` for a malformed binary stream and `22021` for a text payload
/// that is not UTF-8. The caller owns rollback on error.
pub fn copy_from_bytes_in(
    engine: &dyn StorageEngine,
    copy: &ast::Copy,
    data: &[u8],
    txn: nusadb_core::TxnId,
) -> Result<usize, Error> {
    run_copy_from(copy, data, engine, txn)
}

/// [`copy_from_bytes_in`] under a connection's session: its user and `SET` variables.
///
/// A column default, a trigger and anything else the load evaluates then see the role that issued
/// it, its zone, `search_path`, block start and `current_setting` values, as they would in an
/// `INSERT`. COPY runs outside the ordinary statement pipeline, on a thread that may last have run
/// another connection's statement, so nothing else pins them.
///
/// # Errors
/// As [`copy_from_bytes_in`]. The caller owns rollback on error.
#[allow(
    clippy::implicit_hasher,
    reason = "the wire server's per-connection GUC store is a default-hasher HashMap"
)]
pub fn copy_from_bytes_with_settings_in(
    engine: &dyn StorageEngine,
    copy: &ast::Copy,
    data: &[u8],
    user: &str,
    settings: &HashMap<String, String>,
    txn: nusadb_core::TxnId,
) -> Result<usize, Error> {
    session_ctx::set_session_user_with_settings(engine, user, settings);
    run_copy_from(copy, data, engine, txn)
}

/// Resolve the table an unqualified table-form `COPY` names under a connection's session.
///
/// It resolves as in any other statement: the session's temporary table first, then the
/// `search_path` in order, passing over another session's temporary schema. The schema is written into `copy`, so the access check and the transfer
/// that follow it are about the same table. A name found nowhere, or a `copy` already qualified,
/// stays as it is.
///
/// # Errors
/// Propagates storage errors.
#[allow(
    clippy::implicit_hasher,
    reason = "the wire server's per-connection GUC store is a default-hasher HashMap"
)]
pub fn resolve_copy_table(
    engine: &dyn StorageEngine,
    copy: &mut ast::Copy,
    settings: &HashMap<String, String>,
    user: &str,
    txn: nusadb_core::TxnId,
) -> Result<(), Error> {
    if copy.query.is_some() || copy.schema.is_some() {
        return Ok(());
    }
    let temp = settings.get(crate::CONNECTION_TEMP_SCHEMA_SETTING).cloned();
    let path = function::search_path_for(
        engine,
        settings.get("search_path").map(String::as_str),
        user,
    );
    // The path passes over another session's temporary schema, as it does for a role with no
    // access to it.
    let own = temp.clone();
    let path = path
        .into_iter()
        .filter(|schema| !temp_schemas::is_other_sessions(engine, schema, own.as_deref()));
    for schema in temp.into_iter().chain(path) {
        if engine
            .lookup_table_as_of_in(txn, &schema, &copy.table)?
            .is_some()
        {
            copy.schema = Some(schema);
            break;
        }
    }
    Ok(())
}

/// `COPY <table> TO STDOUT` within a caller-owned transaction — the read-only counterpart of
/// [`copy_from_in`]. Text and CSV only; [`copy_to_bytes_in`] serves every format.
///
/// # Errors
/// Propagates lookup and rendering errors, and refuses a binary `COPY`, whose output is not text.
/// The caller owns rollback on error.
pub fn copy_to_in(
    engine: &dyn StorageEngine,
    copy: &ast::Copy,
    user: &str,
    txn: nusadb_core::TxnId,
) -> Result<(usize, String), Error> {
    text_copy_output(copy)?;
    let (count, _, bytes) = run_copy_to(copy, user, &pinned_zone_settings(), engine, txn)?;
    Ok((count, copy_output_text(bytes)?))
}

/// [`copy_to_in`] for any format, returning the payload as bytes (a binary `COPY` renders the
/// complete binary stream).
///
/// # Errors
/// Propagates lookup and rendering errors. The caller owns rollback on error.
pub fn copy_to_bytes_in(
    engine: &dyn StorageEngine,
    copy: &ast::Copy,
    user: &str,
    txn: nusadb_core::TxnId,
) -> Result<(usize, Vec<u8>), Error> {
    run_copy_to(copy, user, &pinned_zone_settings(), engine, txn)
        .map(|(count, _, bytes)| (count, bytes))
}

/// [`copy_to_bytes_in`] that also reports how many columns each copied row carries, which the
/// wire protocol announces before the data.
///
/// # Errors
/// As [`copy_to_bytes_in`]. The caller owns rollback on error.
pub fn copy_to_bytes_with_columns_in(
    engine: &dyn StorageEngine,
    copy: &ast::Copy,
    user: &str,
    txn: nusadb_core::TxnId,
) -> Result<(usize, usize, Vec<u8>), Error> {
    run_copy_to(copy, user, &pinned_zone_settings(), engine, txn)
}

/// [`copy_to_bytes_with_columns_in`] under a connection's `SET` variables.
///
/// The query of a `COPY (<query>) TO STDOUT` then runs like any other statement of the connection,
/// under its zone, `search_path`, block start and `current_setting` values. The rows render in that
/// zone.
///
/// # Errors
/// As [`copy_to_bytes_in`]. The caller owns rollback on error.
#[allow(
    clippy::implicit_hasher,
    reason = "the wire server's per-connection GUC store is a default-hasher HashMap"
)]
pub fn copy_to_bytes_with_settings_in(
    engine: &dyn StorageEngine,
    copy: &ast::Copy,
    user: &str,
    settings: &HashMap<String, String>,
    txn: nusadb_core::TxnId,
) -> Result<(usize, usize, Vec<u8>), Error> {
    run_copy_to(copy, user, settings, engine, txn)
}

/// The number of columns a table-form `COPY ... FROM STDIN` loads: the listed columns, or every
/// column of the target table when none are listed.
///
/// # Errors
/// `42P01` for an unknown table, and the errors of an invalid column list.
pub fn copy_column_count_in(
    engine: &dyn StorageEngine,
    copy: &ast::Copy,
    txn: nusadb_core::TxnId,
) -> Result<usize, Error> {
    dml::copy_table_column_count(copy, engine, txn)
}

/// Refuse a binary `COPY` where the caller can only take text output.
fn text_copy_output(copy: &ast::Copy) -> Result<(), Error> {
    if copy.format.kind == ast::CopyFormatKind::Binary {
        return Err(Error::InvalidStatement(
            "binary COPY output is not text; read it as bytes".to_owned(),
        ));
    }
    Ok(())
}

/// The rendered text or CSV payload as a `String`. Every field is rendered from a `String`, so the
/// conversion cannot fail in practice; a failure is reported rather than assumed away.
fn copy_output_text(bytes: Vec<u8>) -> Result<String, Error> {
    String::from_utf8(bytes)
        .map_err(|_| Error::Internal("COPY text output is not valid UTF-8".to_owned()))
}

/// Execute `COPY <table> FROM STDIN`: bulk-load the text-format `data` into the table in a
/// single auto-committed transaction, returning the number of rows inserted.
///
/// The load is all-or-nothing: a malformed row or a constraint violation rolls the whole copy back
/// (the same semantics a single multi-row `INSERT` would have).
///
/// # Errors
/// Propagates parse, type, and constraint errors; the transaction is rolled back on any failure.
pub fn copy_from(engine: &dyn StorageEngine, copy: &ast::Copy, data: &str) -> Result<usize, Error> {
    let txn = engine.begin(IsolationLevel::default())?;
    match run_copy_from(copy, data.as_bytes(), engine, txn) {
        // A failed commit (e.g. ENOSPC appending CommitTxn) must roll back, or the transaction leaks
        // in `active` with its locks held and purge stalls forever. The `?`
        // that used to be here threw without rolling back.
        Ok(count) => match deferred::commit(engine, txn) {
            Ok(()) => Ok(count),
            Err(err) => {
                let _ = deferred::rollback(engine, txn);
                Err(err)
            },
        },
        Err(err) => {
            let _ = deferred::rollback(engine, txn);
            Err(err)
        },
    }
}

/// Execute `COPY <table> TO STDOUT`: render the table's rows in the text format in a single
/// read-only transaction, returning the row count and the rendered payload (newline-terminated).
///
/// The wire server streams the payload back as `CopyData` framed by `CopyOutResponse`/`CopyDone`.
///
/// # Errors
/// Propagates lookup and rendering errors; the transaction is rolled back on any failure.
pub fn copy_to(
    engine: &dyn StorageEngine,
    copy: &ast::Copy,
    user: &str,
) -> Result<(usize, String), Error> {
    text_copy_output(copy)?;
    let txn = engine.begin(IsolationLevel::default())?;
    match run_copy_to(copy, user, &pinned_zone_settings(), engine, txn)
        .and_then(|(count, _, bytes)| copy_output_text(bytes).map(|text| (count, text)))
    {
        // A failed commit must roll back rather than leak the transaction,
        // mirroring `copy_from` above — even though a read-only COPY TO commits with an empty undo
        // set and so rarely reaches a failing durability point.
        Ok(out) => match deferred::commit(engine, txn) {
            Ok(()) => Ok(out),
            Err(err) => {
                let _ = deferred::rollback(engine, txn);
                Err(err)
            },
        },
        Err(err) => {
            let _ = deferred::rollback(engine, txn);
            Err(err)
        },
    }
}

/// Execute `plan` inside an already-open transaction `txn` — the caller owns the transaction
/// lifecycle (begin / commit / rollback).
///
/// This lets a caller run **analysis and execution under one transaction** so schema resolution and
/// the statement see the same snapshot: begin a txn, `analyze` through a catalog bound to it, then
/// `execute_in_txn` the resulting plan. Transaction-control plans (`BEGIN`/`COMMIT`/`ROLLBACK`) are
/// rejected here exactly as [`execute`] rejects them — they require a [`Session`].
///
/// # Errors
/// Propagates execution errors; never commits or rolls back `txn`.
pub fn execute_in_txn(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // Refresh the READ COMMITTED / READ UNCOMMITTED statement snapshot exactly once, here at the
    // buffered-execution choke-point every protocol reaches: simple-query (Session), extended-query
    // / prepared statement (wire `run_stmt_in_state` → `execute_in_txn_as_with_settings`), and
    // auto-commit. `dispatch` must NOT do this — it recurses for `Batch` desugars and is re-entered
    // by triggers / stored-procedure / DO bodies, which run within the SAME statement snapshot
    // `execute_in_txn` is never re-entered per-operator, so it fires once.
    run_statement_atomically(engine, txn, || match plan {
        PhysicalPlan::BeginTransaction(_)
        | PhysicalPlan::Commit { .. }
        | PhysicalPlan::Rollback { .. }
        | PhysicalPlan::PrepareTransaction(_)
        | PhysicalPlan::CommitPrepared(_)
        | PhysicalPlan::RollbackPrepared(_)
        | PhysicalPlan::SetTransaction(_)
        | PhysicalPlan::SetSessionCharacteristics(_) => Err(Error::Internal(
            "transaction-control plan reached an entry point with no session".to_owned(),
        )),
        other => dispatch(other, engine, txn),
    })
}

/// Like [`execute_in_txn`], but runs as session `user`.
///
/// `CURRENT_USER` / `SESSION_USER` and row-level-security predicates then observe the connection's
/// authenticated identity, rather than the default bootstrap user.
///
/// The wire server calls this with the user it authenticated; that same user must drive the
/// [`Catalog`](crate::Catalog) used for analysis (so policy selection and the RLS superuser bypass
/// agree with the predicate's `CURRENT_USER` at execution).
///
/// # Errors
/// Propagates execution errors; never commits or rolls back `txn`.
pub fn execute_in_txn_as(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
) -> Result<ExecutionResult, Error> {
    session_ctx::set_session_user(user);
    execute_in_txn(plan, engine, txn)
}

/// Like [`execute_in_txn_as`], but also pins the connection's `SET` variables.
///
/// `current_setting` and the session built-ins then observe an earlier `SET name = …`. The
/// wire server keeps a per-connection settings map (session-state-over-wire) and passes it here for
/// every statement.
///
/// # Errors
/// Propagates execution errors; never commits or rolls back `txn`.
#[allow(
    clippy::implicit_hasher,
    reason = "the wire server's per-connection GUC store is a default-hasher HashMap; generalising \
              the hasher would force every caller to name a type parameter for no benefit"
)]
pub fn execute_in_txn_as_with_settings(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    settings: &HashMap<String, String>,
) -> Result<ExecutionResult, Error> {
    session_ctx::set_session_user_with_settings(engine, user, settings);
    execute_in_txn(plan, engine, txn)
}

/// Render `SHOW ALL`: one row of `(name, setting, description)` for each built-in parameter, then
/// for each application parameter the session has set, in name order, each read as `value` reads
/// it.
fn show_all_rows<'a>(
    value: impl Fn(&str) -> String,
    set: impl Iterator<Item = &'a String>,
) -> ExecutionResult {
    let mut rows: Vec<(String, String, String)> = session_ctx::BUILT_IN_PARAMETERS
        .iter()
        .map(|(name, description)| {
            let setting = value(&name.to_ascii_lowercase());
            ((*name).to_owned(), setting, (*description).to_owned())
        })
        .collect();
    for name in set.filter(|n| n.contains('.') && !session_ctx::is_server_kept_setting(n)) {
        rows.push((name.clone(), value(name), String::new()));
    }
    rows.sort_by_key(|(name, ..)| name.to_ascii_lowercase());
    ExecutionResult::Rows {
        columns: vec![
            "name".to_owned(),
            "setting".to_owned(),
            "description".to_owned(),
        ],
        rows: rows
            .into_iter()
            .map(|(n, s, d)| {
                vec![
                    ast::Value::Text(n),
                    ast::Value::Text(s),
                    ast::Value::Text(d),
                ]
            })
            .collect(),
        command: RowsCommand::Select,
    }
}

/// The rows of `nusadb_settings`: what `SHOW ALL` lists, as the running statement's session reads
/// each parameter.
fn settings_rows() -> Vec<Row> {
    let set = session_ctx::set_parameter_names();
    match show_all_rows(
        |name| {
            session_ctx::current_setting_value(name, true)
                .ok()
                .flatten()
                .unwrap_or_default()
        },
        set.iter(),
    ) {
        ExecutionResult::Rows { rows, .. } => rows,
        _ => Vec::new(),
    }
}

/// Render `SHOW ALL` against an explicit per-connection `SET` store, as
/// [`show_session_variable`] renders one parameter.
#[must_use]
#[allow(
    clippy::implicit_hasher,
    reason = "the wire server's per-connection GUC store is a default-hasher HashMap"
)]
pub fn show_all_session_variables(settings: &HashMap<String, String>) -> ExecutionResult {
    show_all_rows(
        |name| match show_session_variable(name, settings) {
            ExecutionResult::Rows { mut rows, .. } => match rows.pop().and_then(|mut r| r.pop()) {
                Some(ast::Value::Text(v)) => v,
                _ => String::new(),
            },
            _ => String::new(),
        },
        settings.keys(),
    )
}

/// Render `SHOW name` against an explicit per-connection `SET` store (session-state-over-wire).
///
/// An explicit `SET` wins, else a well-known read-only/session GUC reports its honest built-in default
/// (so `SHOW server_version` / `SHOW transaction_isolation` are useful), else the empty string. Kept
/// consistent with [`execute_in_txn_as_with_settings`]'s `current_setting`.
#[must_use]
#[allow(
    clippy::implicit_hasher,
    reason = "the wire server's per-connection GUC store is a default-hasher HashMap"
)]
pub fn show_session_variable(name: &str, settings: &HashMap<String, String>) -> ExecutionResult {
    // A reserved key holds the server's own connection state, never a client-visible parameter:
    // it reads as unset whatever the snapshot carries.
    let value = settings
        .get(name)
        .filter(|_| !crate::is_reserved_setting(name))
        .cloned()
        .or_else(|| reported_default(name))
        .unwrap_or_default();
    ExecutionResult::Rows {
        columns: vec![name.to_owned()],
        rows: vec![vec![ast::Value::Text(value)]],
        command: RowsCommand::Select,
    }
}

/// What `SHOW name` and `current_setting(name)` report for a built-in parameter the session has
/// not set, or `None` for one with no default to report.
fn reported_default(name: &str) -> Option<String> {
    match name {
        "transaction_isolation" | "default_transaction_isolation" => {
            Some(isolation_guc_text(IsolationLevel::default()).to_owned())
        },
        // A memory/timeout GUC read after a `RESET` (or never set) reports its effective default
        // rather than an empty string: the process work-memory budget (or spill threshold), and
        // `0` for a disabled statement timeout.
        "work_mem" => Some(ops::format_work_mem(ops::reported_work_mem())),
        "statement_timeout" => Some("0".to_owned()),
        "max_autocommit_retries" => Some(crate::retry::default_retries().to_string()),
        _ => session_ctx::builtin_guc_static_default(name).map(ToOwned::to_owned),
    }
}

/// Streaming counterpart of [`execute_in_txn_as`].
///
/// Delivers a `SELECT`'s rows to `sink` one at a time instead of returning a `Vec`, so the wire
/// server can write `DataRow` frames to the socket as rows are produced rather than buffering the
/// whole result set. `txn` is caller-managed (never committed or rolled back here), exactly like
/// `execute_in_txn_as`. A plain `SELECT` streams through `stream_op`; every other statement runs
/// buffered and is replayed into the sink, so the observable result (and `StreamOutcome`) matches
/// what `execute_in_txn_as` would produce.
///
/// # Errors
/// Propagates execution errors and any error returned by `sink`; never commits or rolls back `txn`.
pub fn execute_in_txn_as_streaming(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    sink: &mut dyn RowSink,
) -> Result<StreamOutcome, Error> {
    session_ctx::set_session_user(user);
    read_only::check_plan(&plan, engine, txn)?;
    if let PhysicalPlan::Select(op, _est) = plan {
        // Streaming SELECT skips `execute_in_txn`, so it takes the statement snapshot and mark
        // here: keeping every protocol's reads on one statement snapshot is the whole point.
        return run_statement_atomically(engine, txn, || {
            // Mirror `dispatch`'s per-statement clock pin (bypassed here because we skip `dispatch`).
            let _clock = clock::enter_statement(txn);
            // Pin the engine + transaction for a NusaScript function call in the streamed
            // projection (this path skips `execute_in_txn`, where the buffered path pins it).
            let _exec_ctx = eval::bind_exec_context(engine, txn);
            stream_select_rows(&op, engine, txn, sink)
        });
    }
    // Capture the row shape before the plan is consumed so a replayed RETURNING set is typed.
    let types = describe_column_types(&plan);
    let origins = if sink.wants_origins() {
        Some(describe::plan_column_origins(&plan, engine, txn)?)
    } else {
        None
    };
    replay_into_sink(
        execute_in_txn(plan, engine, txn)?,
        &types,
        origins.as_deref(),
        sink,
    )
}

/// Like [`execute_in_txn_as_streaming`], but also pins the connection's `SET` variables.
///
/// A streamed `SELECT current_setting(…)` then reflects an earlier `SET`. Used by the wire server's
/// extended-query path, which carries a per-connection settings map.
///
/// # Errors
/// Propagates execution errors and any error returned by `sink`; never commits or rolls back `txn`.
#[allow(
    clippy::implicit_hasher,
    reason = "the wire server's per-connection GUC store is a default-hasher HashMap"
)]
pub fn execute_in_txn_as_streaming_with_settings(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    settings: &HashMap<String, String>,
    sink: &mut dyn RowSink,
) -> Result<StreamOutcome, Error> {
    session_ctx::set_session_user_with_settings(engine, user, settings);
    read_only::check_plan(&plan, engine, txn)?;
    if let PhysicalPlan::Select(op, _est) = plan {
        // Streaming SELECT skips `execute_in_txn`, so it takes the statement snapshot and mark
        // here, keeping the extended-query streaming path on one snapshot.
        return run_statement_atomically(engine, txn, || {
            let _clock = clock::enter_statement(txn);
            // Pin the engine + transaction for a NusaScript function call in the streamed
            // projection (this path skips `execute_in_txn`, where the buffered path pins it).
            let _exec_ctx = eval::bind_exec_context(engine, txn);
            stream_select_rows(&op, engine, txn, sink)
        });
    }
    // Capture the row shape before the plan is consumed so a replayed RETURNING set is typed.
    let types = describe_column_types(&plan);
    let origins = if sink.wants_origins() {
        Some(describe::plan_column_origins(&plan, engine, txn)?)
    } else {
        None
    };
    replay_into_sink(
        execute_in_txn(plan, engine, txn)?,
        &types,
        origins.as_deref(),
        sink,
    )
}

/// Whether `plan` is a cursor statement (`DECLARE`/`FETCH`/`CLOSE`), which needs a per-connection
/// [`CursorStore`] rather than the stateless execution path.
#[must_use]
pub const fn is_cursor_plan(plan: &PhysicalPlan) -> bool {
    matches!(
        plan,
        PhysicalPlan::DeclareCursor { .. }
            | PhysicalPlan::FetchCursor { .. }
            | PhysicalPlan::CloseCursor(_)
    )
}

/// Streaming execution that also serves cursor statements against a per-connection [`CursorStore`].
///
/// A non-cursor plan is handed to [`execute_in_txn_as_streaming_with_settings`] unchanged. A cursor
/// plan is served from `store`: `DECLARE` runs its query in `txn` and materializes the rows, `FETCH`
/// replays the requested rows into `sink` (typed when the cursor knows its column types), `MOVE`
/// repositions, and `CLOSE` discards. `txn` is caller-managed, exactly like the delegate: it is
/// never committed or rolled back here.
///
/// `in_transaction_block` says whether `txn` is an explicit transaction (`BEGIN ... COMMIT`) rather
/// than a single auto-committed statement; a `DECLARE` without `WITH HOLD` is refused outside one.
/// A declared cursor is recorded as belonging to `txn`, so the caller must call
/// [`CursorStore::end_transaction`] when `txn` commits or rolls back, auto-commit included.
///
/// # Errors
/// Propagates execution errors and any error returned by `sink`.
#[allow(
    clippy::implicit_hasher,
    clippy::too_many_arguments,
    reason = "the wire server's per-connection GUC store is a default-hasher HashMap; the arguments \
              are the statement's execution context plus the connection's cursor store and whether \
              the transaction is an explicit block, each a separate concern"
)]
pub fn execute_in_txn_as_streaming_with_cursors(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    settings: &HashMap<String, String>,
    store: &mut CursorStore,
    in_transaction_block: bool,
    sink: &mut dyn RowSink,
) -> Result<StreamOutcome, Error> {
    if !is_cursor_plan(&plan) {
        return execute_in_txn_as_streaming_with_settings(plan, engine, txn, user, settings, sink);
    }
    session_ctx::set_session_user_with_settings(engine, user, settings);
    read_only::check_plan(&plan, engine, txn)?;
    // A cursor statement runs as a statement of its own: on a statement's stack, its stages against
    // one statement share, the large values it reads back counted against it.
    crate::stack::with_statement_stack(move || {
        cursor_plan(plan, engine, txn, store, in_transaction_block, sink)
    })
}

/// The cursor statements of [`execute_in_txn_as_streaming_with_cursors`].
fn cursor_plan(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    store: &mut CursorStore,
    in_transaction_block: bool,
    sink: &mut dyn RowSink,
) -> Result<StreamOutcome, Error> {
    match plan {
        PhysicalPlan::DeclareCursor {
            name, hold, query, ..
        } => {
            store.check_declare(&name, hold, in_transaction_block)?;
            // Types before the plan is consumed, then materialize the rows in this transaction.
            let col_types = describe_column_types(&query);
            let (columns, rows) = if let PhysicalPlan::Select(op, _) = &*query
                && let Some(config) = spill::spill_config()
            {
                let rows = run_statement_atomically(engine, txn, || {
                    let _clock = clock::enter_statement(txn);
                    let _exec_ctx = eval::bind_exec_context(engine, txn);
                    capture_cursor_rows(op, &config, engine, txn)
                })?;
                (output_columns(op), rows)
            } else {
                let ExecutionResult::Rows { columns, rows, .. } =
                    execute_in_txn(*query, engine, txn)?
                else {
                    return Err(Error::Internal(
                        "a cursor's query did not produce a row set".to_owned(),
                    ));
                };
                (columns, CursorData::Memory(rows))
            };
            let declared = DeclaredCursor {
                columns,
                col_types,
                rows,
                hold,
            };
            store.declare(name, declared, true);
            Ok(StreamOutcome::Other(ExecutionResult::CursorDeclared))
        },
        PhysicalPlan::FetchCursor {
            name,
            direction,
            is_move: true,
        } => Ok(StreamOutcome::Other(ExecutionResult::CursorMoved(
            store.move_cursor(&name, direction)?,
        ))),
        PhysicalPlan::FetchCursor {
            name, direction, ..
        } => {
            let fetched = store.fetch(&name, direction)?;
            // Advertise the cursor's column types when it has them, else fall back to names only —
            // the same typed/untyped choice `replay_into_sink` makes for a buffered row set.
            if fetched.col_types.len() == fetched.columns.len() {
                sink.columns_typed(&fetched.columns, &fetched.col_types)?;
            } else {
                sink.columns(&fetched.columns)?;
            }
            let count = fetched.rows.len();
            for row in &fetched.rows {
                sink.row(row)?;
            }
            Ok(StreamOutcome::Rows {
                columns: fetched.columns,
                count,
                command: RowsCommand::Fetch,
            })
        },
        PhysicalPlan::CloseCursor(target) => {
            store.close(&target)?;
            Ok(StreamOutcome::Other(ExecutionResult::CursorClosed))
        },
        _ => unreachable!("is_cursor_plan admits only the three cursor plans"),
    }
}

/// Whether `plan` is a prepared-statement command (`PREPARE`/`EXECUTE`/`DEALLOCATE`), which needs
/// a per-connection [`PreparedStore`] rather than the stateless execution path.
#[must_use]
pub const fn is_prepare_plan(plan: &PhysicalPlan) -> bool {
    matches!(
        plan,
        PhysicalPlan::Prepare { .. } | PhysicalPlan::Execute { .. } | PhysicalPlan::Deallocate(_)
    )
}

/// Streaming execution that also serves `PREPARE` / `EXECUTE` / `DEALLOCATE` against a per-connection
/// [`PreparedStore`].
///
/// A non-prepared plan is handed to [`execute_in_txn_as_streaming_with_settings`] unchanged. `PREPARE`
/// stores the un-analyzed statement and its placeholder count; `DEALLOCATE` discards one or all;
/// `EXECUTE` binds the stored statement's `$1..$n` to the given constant values, then analyzes, plans
/// and streams the bound statement in `txn` — so a prepared `SELECT` streams and a prepared
/// data-modifying statement reports its row count. `txn` is caller-managed, exactly like the delegate
/// — never committed or rolled back here.
///
/// # Errors
/// Propagates execution errors and any error returned by `sink`.
#[allow(
    clippy::implicit_hasher,
    reason = "the wire server's per-connection GUC store is a default-hasher HashMap"
)]
pub fn execute_in_txn_as_streaming_with_prepared(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
    settings: &HashMap<String, String>,
    store: &mut PreparedStore,
    sink: &mut dyn RowSink,
) -> Result<StreamOutcome, Error> {
    if !is_prepare_plan(&plan) {
        return execute_in_txn_as_streaming_with_settings(plan, engine, txn, user, settings, sink);
    }
    session_ctx::set_session_user_with_settings(engine, user, settings);
    match plan {
        PhysicalPlan::Prepare {
            name,
            statement,
            param_count,
        } => {
            store.prepare(name, *statement, param_count)?;
            Ok(StreamOutcome::Other(ExecutionResult::Prepared))
        },
        PhysicalPlan::Deallocate(target) => {
            store.deallocate(&target)?;
            Ok(StreamOutcome::Other(ExecutionResult::Deallocated))
        },
        PhysicalPlan::Execute { name, args } => {
            let (statement, param_count) = store.lookup(&name)?;
            if args.len() != param_count {
                return Err(Error::FunctionArgs(format!(
                    "prepared statement \"{name}\" expects {param_count} parameter(s), got {}",
                    args.len()
                )));
            }
            // Bind the constant arguments to `$1..$n`, then analyze + plan the bound statement under
            // this connection's transaction and search path (the session user drives row-level
            // security, so `EXECUTE` cannot bypass it) and stream it like a directly submitted one.
            let bound = crate::params::substitute_values(statement, &args)?;
            let catalog = SessionCatalog::new(
                engine,
                txn,
                user,
                function::search_path_for(
                    engine,
                    settings.get("search_path").map(String::as_str),
                    user,
                ),
                settings,
            );
            let logical = crate::analyze(bound, &catalog)?;
            let physical = crate::plan(logical);
            execute_in_txn_as_streaming_with_settings(physical, engine, txn, user, settings, sink)
        },
        _ => unreachable!("is_prepare_plan admits only PREPARE / EXECUTE / DEALLOCATE"),
    }
}

/// A statement's output shape: its column names and, parallel to them, their types.
pub type ColumnShape = (Vec<String>, Vec<ColumnType>);

/// The output column names and types of an `EXECUTE` plan, without running it: the prepared
/// statement bound to the plan's arguments, analyzed under `catalog` and planned. `None` for any
/// other plan.
///
/// # Errors
/// The errors `EXECUTE` itself would raise before running: an unknown prepared statement, a wrong
/// argument count, and analysis errors of the bound statement.
pub fn describe_prepared_execute(
    plan: &PhysicalPlan,
    store: &PreparedStore,
    catalog: &dyn crate::analyzer::Catalog,
) -> Result<Option<ColumnShape>, Error> {
    let PhysicalPlan::Execute { name, args } = plan else {
        return Ok(None);
    };
    let (statement, param_count) = store.lookup(name)?;
    if args.len() != param_count {
        return Err(Error::FunctionArgs(format!(
            "prepared statement \"{name}\" expects {param_count} parameter(s), got {}",
            args.len()
        )));
    }
    let bound = crate::params::substitute_values(statement, args)?;
    let physical = crate::plan(crate::analyze(bound, catalog)?);
    Ok(Some((
        describe_columns(&physical),
        describe_column_types(&physical),
    )))
}

/// Replay a finished [`ExecutionResult`] into `sink` for a non-streamed statement: a row result
/// announces its columns then pushes each row; anything else passes through as
/// [`StreamOutcome::Other`]. Keeps the streaming entry points behaviourally identical to the
/// buffered ones.
///
/// `types` are the plan's output column types (from [`describe_column_types`]), captured before the
/// plan was executed. When they line up element-for-element with the produced columns the typed
/// `RowSink::columns_typed` is used so a buffered-but-replayed row set (notably
/// `INSERT/UPDATE/DELETE ... RETURNING`) advertises its real per-column types over the wire, exactly
/// like a streamed `SELECT` — without them a `RETURNING <int col>` would be reported as text. A
/// length mismatch (a row-producing plan `describe_column_types` does not cover) falls back to the
/// untyped form rather than risk a name/type misalignment.
///
/// # Errors
/// Propagates any error returned by `sink`.
fn replay_into_sink(
    result: ExecutionResult,
    types: &[ColumnType],
    origins: Option<&[Option<ColumnOrigin>]>,
    sink: &mut dyn RowSink,
) -> Result<StreamOutcome, Error> {
    match result {
        ExecutionResult::Rows {
            columns,
            rows,
            command,
        } => {
            if let Some(origins) = origins
                && types.len() == columns.len()
                && origins.len() == columns.len()
            {
                sink.columns_described(&columns, types, origins)?;
            } else if types.len() == columns.len() {
                sink.columns_typed(&columns, types)?;
            } else {
                sink.columns(&columns)?;
            }
            for row in &rows {
                sink.row(row)?;
            }
            Ok(StreamOutcome::Rows {
                columns,
                count: rows.len(),
                command,
            })
        },
        other => Ok(StreamOutcome::Other(other)),
    }
}

/// The output column names a [`PhysicalPlan`] would produce, **without executing it**.
///
/// For the extended-query `Describe` metadata path: a `Describe(Portal)` must report the row
/// shape without running the statement — running it there would apply the statement's side effects
/// (INSERT/UPDATE/DELETE/DDL commit) before `Execute`, violating the protocol. Returns the
/// column names for a row-producing plan (`SELECT`, or `EXPLAIN`'s single text column) and an empty
/// list for a command that returns no rows.
#[must_use]
pub fn describe_columns(plan: &PhysicalPlan) -> Vec<String> {
    match plan {
        PhysicalPlan::Select(op, _) => output_columns(op),
        // Must match the column name `execute` emits for EXPLAIN so a Describe-before-Execute and
        // the executed result agree.
        PhysicalPlan::Explain(..) => vec!["plan".to_owned()],
        // A set operation produces a row set; its output columns come from the left branch.
        PhysicalPlan::SetOperation(p) => p.columns.clone(),
        // `INSERT/UPDATE/DELETE ... RETURNING` produce a row set; report projected columns.
        PhysicalPlan::Insert(p) => p.returning.iter().map(|r| r.name.clone()).collect(),
        PhysicalPlan::Update(p) => p.returning.iter().map(|r| r.name.clone()).collect(),
        PhysicalPlan::Delete(p) => p.returning.iter().map(|r| r.name.clone()).collect(),
        // A `CALL` of a procedure with output parameters returns one row of them.
        PhysicalPlan::Call(p) => p.outputs.iter().map(|(name, _)| name.clone()).collect(),
        // `SHOW name` reports one row in a column named after the variable.
        PhysicalPlan::ShowVariable(name) => vec![name.clone()],
        // Catalog introspection row shapes.
        PhysicalPlan::ShowTables => vec!["table".to_owned()],
        PhysicalPlan::ShowColumns(_) => {
            vec![
                "column".to_owned(),
                "type".to_owned(),
                "nullable".to_owned(),
            ]
        },
        _ => Vec::new(),
    }
}

/// The output column **types** a [`PhysicalPlan`] would produce, parallel to [`describe_columns`].
///
/// Same plan coverage and column order as the names, so for a row-producing plan
/// `describe_columns(plan)` and `describe_column_types(plan)` line up element-for-element. A
/// connection that negotiated the typed row description receives these as per-column type tags;
/// one that did not still gets names only.
///
/// A `SELECT`'s types come from the analyzer, which resolved and checked them. The
/// catalog-introspection and `SHOW`/`EXPLAIN` arms below hand-write theirs instead, so they can be
/// wrong in a way a `SELECT` cannot: this doc used to say they are all text, and `SHOW COLUMNS`
/// emits a boolean. Whatever is written here has to be what the plan's executor actually sends —
/// `introspection_plans_advertise_the_types_they_send` holds the two together.
#[must_use]
pub fn describe_column_types(plan: &PhysicalPlan) -> Vec<ColumnType> {
    match plan {
        PhysicalPlan::Select(op, _) => output_column_types(op),
        // `EXPLAIN`'s single "plan" column, `SHOW name`'s value, and `SHOW TABLES`' table name are
        // all text.
        PhysicalPlan::Explain(..) | PhysicalPlan::ShowVariable(_) | PhysicalPlan::ShowTables => {
            vec![ColumnType::Text]
        },
        // A set operation's row shape is its branches' UNIFIED typing;
        // the column NAMES still come from the leftmost branch.
        PhysicalPlan::SetOperation(p) => p.column_types.clone(),
        PhysicalPlan::Call(p) => p.outputs.iter().map(|(_, ty)| *ty).collect(),
        PhysicalPlan::Insert(p) => p.returning.iter().map(|r| r.expr.ty).collect(),
        PhysicalPlan::Update(p) => p.returning.iter().map(|r| r.expr.ty).collect(),
        PhysicalPlan::Delete(p) => p.returning.iter().map(|r| r.expr.ty).collect(),
        // `SHOW COLUMNS` reports column / type / nullable. The first two are text; the third is
        // the boolean `run_show_columns` actually emits. It was declared text here, which made the
        // row description tell a typed client `TEXT` and then hand it `true`/`false` — the one
        // thing a type tag exists to prevent.
        PhysicalPlan::ShowColumns(_) => {
            vec![ColumnType::Text, ColumnType::Text, ColumnType::Bool]
        },
        _ => Vec::new(),
    }
}

/// A result-cache key: `(session user, plan rendering)`.
type ResultCacheKey = (String, String);

/// A cached query result: the data-version it was computed at, plus its output column names and rows.
type CachedQueryResult = (u64, Vec<String>, Vec<Row>);

/// The SQL-standard text for an isolation level, as `SHOW transaction_isolation` reports it.
const fn isolation_guc_text(level: IsolationLevel) -> &'static str {
    match level {
        IsolationLevel::ReadUncommitted => "read uncommitted",
        IsolationLevel::ReadCommitted => "read committed",
        IsolationLevel::RepeatableRead => "repeatable read",
        IsolationLevel::Serializable => "serializable",
    }
}

/// Stateful executor across many statements. Holds at most one active
/// explicit transaction so `BEGIN ... statements ... COMMIT` runs every
/// intermediate statement inside that one transaction.
///
/// When no explicit transaction is open, statements auto-commit individually
/// (the same behavior the one-shot [`execute`] gives).
///
/// `Drop` best-effort-rolls back any still-open transaction so a panicking
/// caller does not leak a transaction in the engine.
pub struct Session<'engine> {
    engine: &'engine dyn StorageEngine,
    current_txn: Option<TxnId>,
    /// Default isolation for transactions this session starts, set by `SET TRANSACTION`.
    default_isolation: IsolationLevel,
    /// Default access mode (`true` = read-only) for transactions this session starts.
    default_read_only: bool,
    /// Whether the currently-active explicit transaction is read-only (set at `BEGIN`).
    txn_read_only: bool,
    /// When the currently-active explicit transaction began (microseconds since the Unix epoch),
    /// the instant `NOW()` reports for every statement in it. Meaningful only while `current_txn`
    /// is set.
    txn_started_micros: i64,
    /// The transaction that has run a statement, if any: once the open transaction has,
    /// `SET TRANSACTION` is refused.
    used_txn: Option<TxnId>,
    /// Generic session-variable store for `SET`/`RESET`/`SHOW`. Variables are
    /// remembered and echoed back, and read by `current_setting(name)`.
    variables: HashMap<String, String>,
    /// Transaction-scoped parameter state: the pre-transaction value of every variable touched
    /// inside the open transaction (restored on `ROLLBACK`, and on `COMMIT` for `SET LOCAL`),
    /// plus the last *session-scoped* (plain `SET`/`RESET`) value, which is what survives a
    /// `COMMIT`. Empty outside a transaction block.
    txn_gucs: TxnGucState,
    /// The session user reported by `CURRENT_USER`/`SESSION_USER` and used to evaluate row-level
    /// security policies. Defaults to [`session_ctx::DEFAULT_USER`]; authentication does not yet
    /// feed a per-connection user into the SQL session (a documented follow-up).
    current_user: String,
    /// The current database name, reported by `CURRENT_DATABASE()`. A single-node NusaDB
    /// instance has one logical database, so this is a static label.
    current_database: String,
    /// The current schema name, reported by `CURRENT_SCHEMA()`. Defaults to `"public"`.
    current_schema: String,
    /// Statements prepared in this session via `PREPARE`, keyed by name. Re-analyzed and run
    /// on `EXECUTE` with the supplied arguments bound to their `$n` placeholders.
    prepared: PreparedStore,
    /// Cursors opened in this session via `DECLARE ... CURSOR`. Each holds the query's rows
    /// materialized at declaration (a stable snapshot) and a position; `FETCH` reads from it and
    /// `CLOSE` discards it. A cursor without `WITH HOLD` closes when its transaction ends; a held one
    /// stays open after its transaction commits.
    cursors: CursorStore,
    /// Result cache: maps `(user, plan)` to the data-version it was computed at plus its
    /// rows. A cached entry is served only in auto-commit, only while the engine's `data_version` is
    /// unchanged (any committed write invalidates every entry), and only for non-volatile plans —
    /// keeping it from ever serving stale, snapshot-wrong, cross-user, or non-deterministic results.
    result_cache: HashMap<ResultCacheKey, CachedQueryResult>,
    /// This session's process-unique id, assigned at [`Session::new`]. It names the session's
    /// temporary schema (`nusadb_temp_<id>`), so two sessions on one engine never share temp tables.
    id: u64,
    /// The name of this session's temporary schema, chosen at [`Session::new`] (see
    /// [`session_temp_schema_name`]).
    temp_schema: String,
    /// Whether this session has created its temporary schema (a `CREATE TEMP TABLE` succeeded), so
    /// [`drop_temp_schema`](Self::drop_temp_schema) knows there is one to drop on disconnect.
    temp_schema_created: bool,
    /// Notices the session's statements raised and the caller has not taken yet
    /// ([`take_notices`](Self::take_notices)).
    notices: crate::notice::NoticeBuffer,
}

/// A [`Session`]'s transaction-scoped parameter state (see `Session::txn_gucs`).
#[derive(Default)]
struct TxnGucState {
    /// Pre-transaction value of every variable touched inside the open transaction
    /// (`None` = it was unset). First write wins — this is what `ROLLBACK` restores.
    backup: HashMap<String, Option<String>>,
    /// The last *session-scoped* (plain `SET`/`RESET`) value per variable — what `COMMIT`
    /// keeps. A variable only ever written with `SET LOCAL` has no entry here.
    pending: HashMap<String, Option<String>>,
}

/// Process-global source of per-session ids. Monotonic, so each [`Session`] names a distinct
/// temporary schema; wrap-around after `u64::MAX` sessions is not a practical concern.
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// A statement stored by `PREPARE`: the un-analyzed body plus its placeholder count.
#[derive(Debug)]
struct PreparedStatement {
    statement: ast::Statement,
    param_count: usize,
}

/// A store of `PREPARE`d statements keyed by name.
///
/// Held by the embedded [`Session`] and, over the wire, by each connection (behind a mutex) so a
/// connected client can `PREPARE` / `EXECUTE` / `DEALLOCATE` — the SQL-level spelling of the
/// extended-query protocol's Parse/Bind.
#[derive(Debug, Default)]
pub struct PreparedStore {
    prepared: HashMap<String, PreparedStatement>,
}

impl PreparedStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Store a prepared statement under `name`. A name already held is refused (`42P05`): the
    /// statement must be deallocated first.
    fn prepare(
        &mut self,
        name: String,
        statement: ast::Statement,
        param_count: usize,
    ) -> Result<(), Error> {
        if self.prepared.contains_key(&name) {
            return Err(Error::Coded {
                message: format!("prepared statement \"{name}\" already exists"),
                sqlstate: "42P05", // duplicate_prepared_statement
            });
        }
        self.prepared.insert(
            name,
            PreparedStatement {
                statement,
                param_count,
            },
        );
        Ok(())
    }

    /// Discard the named prepared statement, or all of them. `Err(PreparedStatementNotFound)` when a
    /// named statement is not held (`DEALLOCATE ALL` never errors).
    fn deallocate(&mut self, target: &ast::DeallocateTarget) -> Result<(), Error> {
        match target {
            ast::DeallocateTarget::All => self.prepared.clear(),
            ast::DeallocateTarget::Name(name) => {
                if self.prepared.remove(name).is_none() {
                    return Err(Error::PreparedStatementNotFound(format!(
                        "prepared statement \"{name}\" does not exist"
                    )));
                }
            },
        }
        Ok(())
    }

    /// The named statement and its placeholder count, cloned for binding.
    /// `Err(PreparedStatementNotFound)` when it is not held.
    fn lookup(&self, name: &str) -> Result<(ast::Statement, usize), Error> {
        let prepared = self.prepared.get(name).ok_or_else(|| {
            Error::PreparedStatementNotFound(format!(
                "prepared statement \"{name}\" does not exist"
            ))
        })?;
        Ok((prepared.statement.clone(), prepared.param_count))
    }
}

/// A cursor opened by `DECLARE ... CURSOR`: the query's rows materialized at declaration plus a
/// scan position. Materializing up front gives a stable snapshot (an INSENSITIVE cursor) and makes
/// every direction — including backward — a simple index move.
#[derive(Debug)]
struct Cursor {
    /// The output column names.
    columns: Vec<String>,
    /// The output column types, parallel to `columns` (so a `FETCH` can advertise them over the
    /// wire). Empty when the declaring context could not supply them, which drops `FETCH` to the
    /// untyped row description.
    col_types: Vec<ColumnType>,
    /// Every row of the cursor's query, captured at `DECLARE`.
    rows: CursorData,
    /// The last-returned row index: `-1` before the first row, `i` on row `i` (`0`-based), and
    /// `rows.len()` after the last row.
    pos: i64,
    /// Declared `WITH HOLD`: kept open after the declaring transaction commits.
    hold: bool,
    /// Declared in a transaction that has not ended yet. A rollback closes such a cursor even when
    /// it is held, since its declaration is undone with the rest of the transaction.
    pending: bool,
    /// The order of the declaration among this store's cursors, compared with a savepoint's mark
    /// to find the cursors declared since it.
    serial: u64,
}

/// A cursor's captured rows: in memory, or (past the work-memory budget, with spill configured)
/// on disk, read back by position.
#[derive(Debug)]
enum CursorData {
    Memory(Vec<Row>),
    Spilled(spill::RandomSpill),
}

impl CursorData {
    const fn len(&self) -> usize {
        match self {
            Self::Memory(rows) => rows.len(),
            Self::Spilled(spill) => spill.len(),
        }
    }

    fn get(&mut self, index: usize) -> Result<Option<Row>, Error> {
        match self {
            Self::Memory(rows) => Ok(rows.get(index).cloned()),
            Self::Spilled(spill) => spill.get(index),
        }
    }
}

/// Check for a cancelled statement once every 1024 rows a `FETCH` has collected.
fn check_cancel_every(collected: usize) -> Result<(), Error> {
    if collected > 0 && collected.is_multiple_of(1024) {
        crate::cancel::check()?;
    }
    Ok(())
}

/// The rows one cursor movement passes over: `count` rows starting at index `first` and stepping by
/// `step` (`1` forward, `-1` backward). `FETCH` reads them; `MOVE` only reports `count`.
#[derive(Debug, Clone, Copy)]
struct Visited {
    first: i64,
    count: i64,
    step: i64,
}

impl Visited {
    /// A movement that passes over no row.
    const NONE: Self = Self {
        first: 0,
        count: 0,
        step: 1,
    };
}

impl Cursor {
    /// The row count as a signed index bound (a cursor never holds more than `i64::MAX` rows).
    fn len(&self) -> i64 {
        i64::try_from(self.rows.len()).unwrap_or(i64::MAX)
    }

    /// The row at signed 0-based index `idx`, cloned; `None` when `idx` is outside `0..len`.
    fn clone_row(&mut self, idx: i64) -> Result<Option<Row>, Error> {
        match usize::try_from(idx) {
            Ok(i) => self.rows.get(i),
            Err(_) => Ok(None),
        }
    }

    /// Step forward over up to `count` rows. The cursor stops on the last row it passed, or after
    /// the last row when fewer than `count` remained.
    fn forward(&mut self, count: i64) -> Visited {
        let start = self.pos;
        let available = (self.len() - 1 - start).max(0);
        let taken = count.min(available);
        self.pos = if count > available {
            self.len()
        } else {
            start + taken
        };
        Visited {
            first: start + 1,
            count: taken,
            step: 1,
        }
    }

    /// Step backward over up to `count` rows (nearest first). The cursor stops on the last row it
    /// passed, or before the first row when fewer than `count` remained.
    fn backward(&mut self, count: i64) -> Visited {
        let start = self.pos;
        let available = start.clamp(0, self.len());
        let taken = count.min(available);
        self.pos = if count > available { -1 } else { start - taken };
        Visited {
            first: start - 1,
            count: taken,
            step: -1,
        }
    }

    /// Land on signed 0-based index `idx`, passing over that one row. Out of range, the cursor ends
    /// up before the first row (negative `idx`) or after the last row, and passes over nothing.
    fn land(&mut self, idx: i64) -> Visited {
        if (0..self.len()).contains(&idx) {
            self.pos = idx;
            Visited {
                first: idx,
                count: 1,
                step: 1,
            }
        } else {
            self.pos = if idx < 0 { -1 } else { self.len() };
            Visited::NONE
        }
    }

    /// `ABSOLUTE n`: 1-based from the start, or from the end when negative (`-1` is the last row);
    /// `0` sits before the first row and passes over nothing.
    fn absolute(&mut self, n: i64) -> Visited {
        match n.cmp(&0) {
            std::cmp::Ordering::Greater => self.land(n - 1),
            std::cmp::Ordering::Less => self.land(self.len() + n),
            std::cmp::Ordering::Equal => {
                self.pos = -1;
                Visited::NONE
            },
        }
    }

    /// Apply a `FETCH`/`MOVE` direction to the position and return the rows it passes over.
    /// Backward directions pass over rows nearest first, which is the order `FETCH` returns them.
    fn reposition(&mut self, direction: ast::FetchDir) -> Visited {
        use ast::FetchDir as D;
        match direction {
            // A zero count re-reads the current row, exactly like `RELATIVE 0`.
            D::Count(0) | D::Forward(Some(0)) | D::Backward(Some(0)) | D::Relative(0) => {
                self.land(self.pos)
            },
            D::Next | D::Forward(None) => self.forward(1),
            D::Prior | D::Backward(None) => self.backward(1),
            D::First => self.absolute(1),
            D::Last => self.absolute(-1),
            D::All | D::ForwardAll => self.forward(i64::MAX),
            D::BackwardAll => self.backward(i64::MAX),
            D::Count(n) | D::Forward(Some(n)) if n > 0 => self.forward(n),
            // A negative `FETCH n` / `FETCH FORWARD n` counts backward. `saturating_neg` keeps
            // `n == i64::MIN` from overflowing (no cursor holds that many rows anyway).
            D::Count(n) | D::Forward(Some(n)) => self.backward(n.saturating_neg()),
            D::Backward(Some(n)) if n > 0 => self.backward(n),
            D::Backward(Some(n)) => self.forward(n.saturating_neg()),
            D::Absolute(n) => self.absolute(n),
            // `RELATIVE n`: `n` positions from the current row. `saturating_add` turns an absurd
            // offset into a landing before the start or past the end rather than an overflow.
            D::Relative(n) => self.land(self.pos.saturating_add(n)),
        }
    }

    /// Read the rows a movement passed over, in that order.
    fn read(&mut self, visited: Visited) -> Result<Vec<Row>, Error> {
        let mut out = Vec::new();
        let mut idx = visited.first;
        for _ in 0..visited.count {
            check_cancel_every(out.len())?;
            let row = self
                .clone_row(idx)?
                .ok_or_else(|| Error::Internal(format!("cursor row {idx} is out of range")))?;
            out.push(row);
            // The rows it collects are the fetching statement's, large values among them.
            crate::memory::poll()?;
            idx += visited.step;
        }
        Ok(out)
    }
}

/// The rows a `FETCH` produced, with the column shape needed to describe them over the wire.
#[derive(Debug)]
pub struct CursorRows {
    /// The cursor's output column names.
    pub columns: Vec<String>,
    /// The output column types, parallel to `columns`; empty when unknown (untyped description).
    pub col_types: Vec<ColumnType>,
    /// The fetched rows, in fetch order.
    pub rows: Vec<Row>,
}

/// A per-connection (or per-session) set of open cursors.
///
/// Owns each cursor's materialized rows and scan position; `DECLARE` inserts, `FETCH` reads and
/// advances, `MOVE` advances, `CLOSE` discards. Held behind the wire server's per-connection lock so
/// cursors are private to one connection and survive across the statements on it. Whoever owns the
/// transaction calls [`end_transaction`](Self::end_transaction) when it ends, which closes the
/// cursors that do not outlive it.
#[derive(Debug, Default)]
pub struct CursorStore {
    cursors: HashMap<String, Cursor>,
    /// The serial the next declared cursor gets.
    next_serial: u64,
    /// The open transaction's savepoints, oldest first, each with the serial of the first cursor
    /// declared after it. Kept in step with the engine's by [`note_savepoint`](Self::note_savepoint),
    /// [`note_release`](Self::note_release) and [`note_rollback_to`](Self::note_rollback_to).
    savepoints: Vec<(String, u64)>,
}

impl CursorStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Refuse a `DECLARE` before its query runs: a cursor without `WITH HOLD` needs an explicit
    /// transaction to belong to (`25P01` otherwise), and the name must not already be open (`42P03`).
    /// The open cursor of that name is left as it was.
    fn check_declare(&self, name: &str, hold: bool, in_transaction: bool) -> Result<(), Error> {
        if !hold && !in_transaction {
            return Err(Error::NoActiveTransaction(
                "DECLARE CURSOR can only be used in transaction blocks (declare it WITH HOLD to \
                 use it outside one)"
                    .to_owned(),
            ));
        }
        if self.cursors.contains_key(name) {
            return Err(Error::DuplicateCursor(format!(
                "cursor \"{name}\" already exists"
            )));
        }
        Ok(())
    }

    /// Open a cursor over an already-materialized row set, positioned before the first row.
    /// `pending` marks a cursor whose declaring transaction is still open.
    fn declare(&mut self, name: String, cursor: DeclaredCursor, pending: bool) {
        let serial = self.next_serial;
        self.next_serial += 1;
        self.cursors.insert(
            name,
            Cursor {
                columns: cursor.columns,
                col_types: cursor.col_types,
                rows: cursor.rows,
                pos: -1,
                hold: cursor.hold,
                pending,
                serial,
            },
        );
    }

    /// A `SAVEPOINT name` succeeded in the open transaction.
    pub fn note_savepoint(&mut self, name: &str) {
        self.savepoints.push((name.to_owned(), self.next_serial));
    }

    /// A `RELEASE SAVEPOINT name` succeeded: the savepoint and every later one are gone, and the
    /// cursors declared under them now belong to the enclosing level.
    pub fn note_release(&mut self, name: &str) {
        if let Some(at) = self.savepoints.iter().rposition(|(n, _)| n == name) {
            self.savepoints.truncate(at);
        }
    }

    /// A `ROLLBACK TO SAVEPOINT name` succeeded: every cursor declared since the savepoint closes,
    /// held or not, as its declaration is undone. Cursors declared before it stay open where they
    /// are. The savepoint stays; later ones are gone.
    pub fn note_rollback_to(&mut self, name: &str) {
        if let Some(at) = self.savepoints.iter().rposition(|(n, _)| n == name)
            && let Some(&(_, since)) = self.savepoints.get(at)
        {
            self.cursors.retain(|_, cursor| cursor.serial < since);
            self.savepoints.truncate(at + 1);
        }
    }

    /// The output column names and types of the named open cursor, without moving it: what a
    /// `FETCH` from it returns. The types are empty when the cursor does not know them.
    ///
    /// # Errors
    /// [`Error::CursorNotFound`] when no cursor of that name is open.
    pub fn describe(&self, name: &str) -> Result<(Vec<String>, Vec<ColumnType>), Error> {
        self.cursors
            .get(name)
            .map(|c| (c.columns.clone(), c.col_types.clone()))
            .ok_or_else(|| Error::CursorNotFound(format!("cursor \"{name}\" does not exist")))
    }

    /// The named open cursor. `Err(CursorNotFound)` when it is not open.
    fn cursor(&mut self, name: &str) -> Result<&mut Cursor, Error> {
        self.cursors
            .get_mut(name)
            .ok_or_else(|| Error::CursorNotFound(format!("cursor \"{name}\" does not exist")))
    }

    /// Apply a `FETCH` to the named cursor. `Err(CursorNotFound)` when it is not open.
    fn fetch(&mut self, name: &str, direction: ast::FetchDir) -> Result<CursorRows, Error> {
        let cursor = self.cursor(name)?;
        let visited = cursor.reposition(direction);
        let rows = cursor.read(visited)?;
        Ok(CursorRows {
            columns: cursor.columns.clone(),
            col_types: cursor.col_types.clone(),
            rows,
        })
    }

    /// Apply a `MOVE` to the named cursor: the same repositioning as `FETCH`, returning how many
    /// rows the fetch would have returned. `Err(CursorNotFound)` when it is not open.
    fn move_cursor(&mut self, name: &str, direction: ast::FetchDir) -> Result<usize, Error> {
        let visited = self.cursor(name)?.reposition(direction);
        Ok(usize::try_from(visited.count).unwrap_or(0))
    }

    /// Close one cursor (`Err(CursorNotFound)` when it is not open) or, for `ALL`, every cursor.
    fn close(&mut self, target: &ast::CloseTarget) -> Result<(), Error> {
        match target {
            ast::CloseTarget::All => self.cursors.clear(),
            ast::CloseTarget::Name(name) => {
                if self.cursors.remove(name).is_none() {
                    return Err(Error::CursorNotFound(format!(
                        "cursor \"{name}\" does not exist"
                    )));
                }
            },
        }
        Ok(())
    }

    /// Whether the open transaction declared a cursor `WITH HOLD`: such a cursor outlives its
    /// transaction, which a prepared transaction cannot promise, so `PREPARE TRANSACTION` refuses.
    #[must_use]
    pub fn has_pending_hold(&self) -> bool {
        self.cursors
            .values()
            .any(|cursor| cursor.hold && cursor.pending)
    }

    /// Settle the cursors at the end of a transaction. Every cursor declared without `WITH HOLD`
    /// closes. On commit the held cursors stay open; on rollback the held cursors declared in that
    /// transaction close too, and only those declared by an earlier, committed transaction remain.
    pub fn end_transaction(&mut self, committed: bool) {
        self.savepoints.clear();
        self.cursors
            .retain(|_, cursor| cursor.hold && (committed || !cursor.pending));
        for cursor in self.cursors.values_mut() {
            cursor.pending = false;
        }
    }
}

/// A cursor's materialized query, ready to be stored by [`CursorStore::declare`].
struct DeclaredCursor {
    columns: Vec<String>,
    col_types: Vec<ColumnType>,
    rows: CursorData,
    hold: bool,
}

impl std::fmt::Debug for Session<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Skip the `&dyn StorageEngine` field — it has no `Debug` impl on the
        // trait object and printing engine state is not the point here.
        f.debug_struct("Session")
            .field("current_txn", &self.current_txn)
            .finish_non_exhaustive()
    }
}

/// Largest row set that the result cache will store — a memory bound.
const MAX_CACHE_ROWS: usize = 10_000;

/// Most entries the result cache holds before it is cleared — a memory bound. A true LRU is
/// a follow-up; clearing on overflow stays correct (entries are only ever served on a version match).
const MAX_CACHE_ENTRIES: usize = 256;

/// Markers in a plan's debug rendering that make its result non-cacheable: volatile or
/// session-dependent built-ins (`NOW`, `RANDOM`, `CURRENT_USER`, …) and user-defined functions (which
/// may be non-deterministic). These are the exact-case [`ast::ScalarFunc`] variant names plus
/// `ScalarUdf`, so a genuine volatile call is never missed; an incidental match (e.g. a quoted
/// identifier) only skips caching, which is always safe. Keep in step with the analyzer's
/// `is_volatile_scalar_func`.
const VOLATILE_PLAN_MARKERS: [&str; 31] = [
    "ScalarUdf",
    // A routine run on each call (a NusaScript function, or a SQL function whose body is a query)
    // holds its body as source text, where the markers here cannot see a volatile call; the plan
    // that calls one is treated as volatile itself.
    "NusaCall",
    // Sequence built-ins advance / read engine + session state per call, so a memoized result would
    // hand out a stale (or duplicate) value — never cache a plan that mentions one.
    "SequenceNext",
    "SequenceCurrent",
    "SequenceSet",
    // Advisory-lock built-ins mutate / read process-global lock state per call; a memoized result
    // would take or report a lock that another session's state has since changed.
    "TryAdvisoryLock",
    "AdvisoryUnlock",
    "AdvisoryUnlockAll",
    // Cancelling another session's statement, or ending the session, acts on that session at
    // every call.
    "CancelSession",
    "TerminateSession",
    "Now",
    "StatementTimestamp",
    "ClockTimestamp",
    "LocalTimestamp",
    "LocalTime",
    "CurrentTimestamp",
    "CurrentDate",
    "CurrentTime",
    "CurrentUser",
    "SessionUser",
    "CurrentSetting",
    "SetConfig",
    "Random",
    "Setseed",
    "UuidGenerateV4",
    "UuidGenerateV7",
    "Version",
    "CurrentDatabase",
    "CurrentSchema",
    "BackendPid",
    // `AGE(ts)` (one-argument) is relative to the current date, so its result must not be cached
    // across days (the two-argument form is deterministic, but the plan rendering cannot distinguish
    // them by name; skipping the cache for both is safe). The CamelCase `Age` is case-sensitive, so a
    // lowercase column named `age` (or words like `average`/`page`) never collides.
    "Age",
];

/// Whether a plan's debug rendering mentions a volatile/non-deterministic call, so its result must not
/// be cached.
fn plan_is_volatile(rendered: &str) -> bool {
    VOLATILE_PLAN_MARKERS
        .iter()
        .any(|marker| rendered.contains(marker))
}

/// The built-ins among [`VOLATILE_PLAN_MARKERS`] whose value can change from one call to the next
/// within a statement. The others are fixed for the statement (`now()`, `current_user`, ...), and a
/// user-defined function, like a table, is read as often as the plan reads it.
const PER_CALL_PLAN_MARKERS: [&str; 13] = [
    "SequenceNext",
    "SequenceCurrent",
    "SequenceSet",
    "TryAdvisoryLock",
    "AdvisoryUnlock",
    "AdvisoryUnlockAll",
    "CancelSession",
    "TerminateSession",
    "ClockTimestamp",
    "Random",
    "Setseed",
    "UuidGenerateV4",
    "UuidGenerateV7",
];

/// Whether a plan's `Debug` rendering names a built-in whose value can change from one call to the
/// next within a statement ([`PER_CALL_PLAN_MARKERS`]): what makes an input that reads no enclosing
/// row run again for each row it is joined to.
pub(crate) fn rendered_plan_varies_per_call(rendered: &str) -> bool {
    PER_CALL_PLAN_MARKERS
        .iter()
        .any(|marker| rendered.contains(marker))
}

/// Whether a plan's `Debug` rendering names any volatile scalar function, or a routine run on each
/// call: also what keeps a CTE written `AS NOT MATERIALIZED` computed once when its body is
/// volatile. The rendering names every `ScalarFunc` the plan holds, so a false positive only
/// computes a CTE once that could have been inlined (the same rows); there are no false negatives.
pub(crate) fn rendered_plan_is_volatile(rendered: &str) -> bool {
    plan_is_volatile(rendered)
}

impl<'engine> Session<'engine> {
    /// Open a new session with no active transaction.
    pub fn new(engine: &'engine dyn StorageEngine) -> Self {
        deferred::session_started();
        char_canon::ensure_snapshot(engine);
        seqcatalog::ensure_legacy_sequences(engine);
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            engine,
            current_txn: None,
            txn_gucs: TxnGucState::default(),
            default_isolation: IsolationLevel::default(),
            default_read_only: false,
            txn_read_only: false,
            txn_started_micros: 0,
            used_txn: None,
            variables: HashMap::new(),
            current_user: session_ctx::DEFAULT_USER.to_owned(),
            current_database: "nusadb".to_owned(),
            current_schema: "public".to_owned(),
            prepared: PreparedStore::new(),
            cursors: CursorStore::new(),
            result_cache: HashMap::new(),
            id,
            temp_schema: ddl::session_temp_schema_name(engine, id),
            temp_schema_created: false,
            notices: crate::notice::NoticeBuffer::new(),
        }
    }

    /// Take the notices the session's statements have raised since the last call, oldest first:
    /// what a wire client at protocol minor 3 receives ahead of each statement's completion (for
    /// example `table "t" does not exist, skipping` from `DROP TABLE IF EXISTS t`).
    ///
    /// At most [`MAX_NOTICES`](crate::notice::MAX_NOTICES) are kept between two calls; past that a
    /// closing `WARNING` counts the ones dropped.
    pub fn take_notices(&mut self) -> Vec<crate::notice::Notice> {
        std::mem::take(&mut self.notices).into_vec()
    }

    /// This session's process-unique id.
    #[must_use]
    pub const fn session_id(&self) -> u64 {
        self.id
    }

    /// The name of this session's temporary schema (`nusadb_temp_<id>`, see
    /// [`session_temp_schema_name`]). A `CREATE TEMP TABLE` creates the table here; an unqualified
    /// name resolves here before the search path.
    #[must_use]
    pub fn temp_schema_name(&self) -> String {
        self.temp_schema.clone()
    }

    /// Drop this session's temporary schema (and every table in it) on disconnect. Best-effort: any
    /// error is rolled back and swallowed — a cleanup at connection end must never panic or surface.
    /// A no-op when the session never created a temp table.
    pub fn drop_temp_schema(&mut self) {
        if !self.temp_schema_created {
            return;
        }
        let name = self.temp_schema_name();
        let result = drop_temp_schema(self.engine, &name);
        if let Err(e) = result {
            tracing::warn!(schema = %name, error = %e, "failed to drop temporary schema on disconnect");
        }
        self.temp_schema_created = false;
    }

    /// Whether the session is inside an explicit `BEGIN ... COMMIT/ROLLBACK`.
    #[must_use]
    pub const fn in_transaction(&self) -> bool {
        self.current_txn.is_some()
    }

    /// The session's open explicit transaction, or `None` in auto-commit.
    ///
    /// A caller that analyzes a statement *before* handing the plan to [`execute`](Self::execute)
    /// must resolve schema names under this transaction's snapshot (via the engine's
    /// `lookup_table_as_of`) when it is `Some`, so DDL done earlier in the same explicit transaction
    /// (`BEGIN; CREATE TABLE t; INSERT INTO t ...`) is visible to the later statements. With `None`
    /// (auto-commit) the latest-committed view (`lookup_table`) is correct, since each prior
    /// statement committed. The wire server threads its per-statement transaction the same way
    /// (see `EngineCatalog`).
    #[must_use]
    pub const fn current_txn(&self) -> Option<TxnId> {
        self.current_txn
    }

    /// The session user reported by `CURRENT_USER`/`SESSION_USER`.
    #[must_use]
    pub fn current_user(&self) -> &str {
        &self.current_user
    }

    /// Set the session user reported by `CURRENT_USER`/`SESSION_USER` (and used for row-level
    /// security). The wire layer calls this once it authenticates a connection; tests use it to run
    /// statements as a chosen user.
    pub fn set_current_user(&mut self, user: impl Into<String>) {
        self.current_user = user.into();
    }

    /// The number of entries currently in the result cache — for monitoring and tests.
    #[must_use]
    pub fn result_cache_len(&self) -> usize {
        self.result_cache.len()
    }

    /// The current database name, reported by `CURRENT_DATABASE()`.
    #[must_use]
    pub fn current_database(&self) -> &str {
        &self.current_database
    }

    /// The current schema name, reported by `CURRENT_SCHEMA()`.
    #[must_use]
    pub fn current_schema(&self) -> &str {
        &self.current_schema
    }

    /// The session's ordered `search_path` schemas — the schemas an unqualified name resolves
    /// through, derived from `SET search_path` (always ending in `public`).
    #[must_use]
    pub fn search_path(&self) -> Vec<String> {
        function::search_path_for(
            self.engine,
            self.variables.get("search_path").map(String::as_str),
            &self.current_user,
        )
    }

    /// The session's `timezone` setting in canonical form, if set — for a caller that analyzes
    /// statements itself and must hand [`Catalog::session_timezone`](crate::Catalog) the value of
    /// THIS session (the thread-local default lags on a fresh or shared thread).
    #[must_use]
    pub fn session_timezone(&self) -> Option<String> {
        self.variables.get("timezone").cloned()
    }

    /// Execute one plan in this session's transaction context. The notices it raises are kept
    /// for [`take_notices`](Self::take_notices).
    pub fn execute(&mut self, plan: PhysicalPlan) -> Result<ExecutionResult, Error> {
        // Whatever this thread raised before belongs to someone else: set it aside, keep only this
        // statement's, and put the rest back.
        let earlier = crate::notice::take_buffer();
        let _ = session_ctx::take_session_writes();
        let mut result = crate::stack::with_statement_stack(|| self.execute_plan(plan));
        // What `set_config` set lasts once the statement succeeded.
        let writes = session_ctx::take_session_writes();
        if result.is_ok() {
            for write in writes {
                if let Err(e) = self.set_variable(write.name, write.value, write.local) {
                    result = Err(e);
                    break;
                }
            }
        }
        self.notices.absorb(crate::notice::take_buffer());
        crate::notice::restore(earlier);
        result
    }

    /// The body of [`execute`](Self::execute).
    fn execute_plan(&mut self, plan: PhysicalPlan) -> Result<ExecutionResult, Error> {
        self.note_statement(&plan);
        // A read-only `SELECT` in auto-commit may be served from / stored in the result cache.
        if matches!(plan, PhysicalPlan::Select(..)) && self.current_txn.is_none() {
            return self.execute_select_cached(plan);
        }
        match plan {
            PhysicalPlan::BeginTransaction(c) => self.begin(c),
            PhysicalPlan::Commit { chain } => self.commit(chain),
            PhysicalPlan::Rollback { chain } => self.rollback(chain),
            PhysicalPlan::PrepareTransaction(gid) => self.prepare_transaction(&gid),
            PhysicalPlan::CommitPrepared(gid) => self.finish_prepared(&gid, true),
            PhysicalPlan::RollbackPrepared(gid) => self.finish_prepared(&gid, false),
            PhysicalPlan::SetTransaction(c) => self.set_transaction(c),
            PhysicalPlan::SetSessionCharacteristics(c) => Ok(self.set_session_characteristics(c)),
            PhysicalPlan::Savepoint(name) => self.savepoint(&name),
            PhysicalPlan::RollbackToSavepoint(name) => self.rollback_to_savepoint(&name),
            PhysicalPlan::ReleaseSavepoint(name) => self.release_savepoint(&name),
            // Outside a transaction block there is nothing for the setting to apply to: warn and
            // do nothing, as the standard says.
            PhysicalPlan::SetConstraints(_) if self.current_txn.is_none() => {
                crate::notice::raise(
                    crate::notice::Severity::Warning,
                    "25P01",
                    "SET CONSTRAINTS can only be used in transaction blocks".to_owned(),
                );
                Ok(ExecutionResult::ConstraintsSet)
            },
            PhysicalPlan::SetVariable { name, value, local } => {
                self.set_variable(name, value, local)
            },
            PhysicalPlan::ShowVariable(name) if name == "all" => {
                let value = |name: &str| match self.show_variable(name) {
                    ExecutionResult::Rows { mut rows, .. } => {
                        match rows.pop().and_then(|mut r| r.pop()) {
                            Some(ast::Value::Text(v)) => v,
                            _ => String::new(),
                        }
                    },
                    _ => String::new(),
                };
                Ok(show_all_rows(value, self.variables.keys()))
            },
            PhysicalPlan::ShowVariable(name) => {
                let set = self.variables.contains_key(&name) && !crate::is_reserved_setting(&name);
                session_ctx::check_showable_parameter(&name, set)?;
                Ok(self.show_variable(&name))
            },
            // A whole schema or database is rebuilt table by table, each in its own transaction.
            PhysicalPlan::Reindex(
                target @ (ast::ReindexTarget::Database(_) | ast::ReindexTarget::Schema(_)),
            ) => {
                if self.current_txn.is_some() {
                    return Err(reindex_in_block());
                }
                char_canon::reindex_each_table(self.engine, &target, None)
            },
            // Prepared-statement control needs the session's statement store.
            PhysicalPlan::Prepare {
                name,
                statement,
                param_count,
            } => {
                self.prepared.prepare(name, *statement, param_count)?;
                Ok(ExecutionResult::Prepared)
            },
            // CHECKPOINT needs a quiesced engine, so it runs outside any data transaction. If this
            // session holds an open explicit transaction the engine refuses (that transaction is
            // active) — the correct answer, with the active count in the message.
            PhysicalPlan::Checkpoint => self
                .engine
                .checkpoint()
                .map(|()| ExecutionResult::CheckpointDone)
                .map_err(Into::into),
            PhysicalPlan::Execute { name, args } => self.execute_prepared(&name, &args),
            // Cursors live in the session (like prepared statements): DECLARE materializes the query,
            // FETCH reads from the stored snapshot, CLOSE discards it.
            PhysicalPlan::DeclareCursor {
                name, hold, query, ..
            } => self.declare_cursor(name, hold, *query),
            PhysicalPlan::FetchCursor {
                name,
                direction,
                is_move: true,
            } => Ok(ExecutionResult::CursorMoved(
                self.cursors.move_cursor(&name, direction)?,
            )),
            PhysicalPlan::FetchCursor {
                name, direction, ..
            } => self.fetch_cursor(&name, direction),
            PhysicalPlan::CloseCursor(target) => {
                self.cursors.close(&target)?;
                Ok(ExecutionResult::CursorClosed)
            },
            PhysicalPlan::Deallocate(target) => {
                self.prepared.deallocate(&target)?;
                Ok(ExecutionResult::Deallocated)
            },
            // A temporary `CREATE TABLE` creates the session's temp schema (in the executor); record
            // that so `drop_temp_schema` cleans it up on disconnect. The flag is set only on success,
            // and `drop_temp_schema` re-checks the schema exists — an explicit-transaction create that
            // later rolls back leaves no schema, so the eventual drop is a harmless no-op.
            other => {
                let created_temp = matches!(&other, PhysicalPlan::CreateTable(p) if p.temporary);
                let result = self.run_within_txn(other);
                if created_temp && result.is_ok() {
                    self.temp_schema_created = true;
                }
                result
            },
        }
    }

    /// Execute an auto-commit `SELECT`, consulting the result cache.
    ///
    /// Safe by construction: caching is enabled only when the engine reports a `data_version` (so any
    /// committed write bumps it and invalidates every entry); a cached row set is reused only while
    /// that version is unchanged; the cache key includes the session user (so row-level security can
    /// never leak across users) and the session's settings (so a later `SET TIME ZONE` is seen); and
    /// a plan whose rendering mentions a volatile/non-deterministic built-in or UDF is never cached
    /// (so `NOW()`/`RANDOM()`/`CURRENT_USER`/… are always recomputed).
    fn execute_select_cached(&mut self, plan: PhysicalPlan) -> Result<ExecutionResult, Error> {
        // Pin the session context up front (run_within_txn re-pins identically on a miss) so the
        // cache-hit path's work_mem enforcement below reads THIS statement's session settings —
        // not whatever the previous statement on this thread pinned.
        self.pin_statement_context();
        let Some(version) = self.engine.data_version() else {
            // The engine does not track a version, so caching cannot be invalidated safely.
            return self.run_within_txn(plan);
        };
        let rendered = format!("{plan:?}");
        if plan_is_volatile(&rendered) {
            return self.run_within_txn(plan);
        }
        // The session's settings are part of the key: the time zone, the date style and the like
        // change what the same plan returns.
        let mut settings: Vec<_> = self.variables.iter().collect();
        settings.sort_unstable();
        let key = (
            self.current_user.clone(),
            format!("{rendered}\n{settings:?}"),
        );
        if let Some((cached_version, columns, rows)) = self.result_cache.get(&key)
            && *cached_version == version
        {
            // The work-memory budget bounds a materialized result regardless of where it came from:
            // a cached row set still occupies memory when served, so enforce it here too — otherwise
            // a query that would fail the budget on a cold run would succeed on a cache hit.
            ops::enforce_work_mem(rows)?;
            return Ok(ExecutionResult::Rows {
                columns: columns.clone(),
                rows: rows.clone(),
                command: RowsCommand::Select,
            });
        }
        let result = self.run_within_txn(plan)?;
        if let ExecutionResult::Rows { columns, rows, .. } = &result
            && rows.len() <= MAX_CACHE_ROWS
        {
            // Bound memory: a simple cap with a clear-on-full policy (a refinement to LRU is a
            // follow-up). Stale entries (older `version`) are simply never served.
            if self.result_cache.len() >= MAX_CACHE_ENTRIES {
                self.result_cache.clear();
            }
            self.result_cache
                .insert(key, (version, columns.clone(), rows.clone()));
        }
        Ok(result)
    }

    /// Run a previously `PREPARE`d statement with `args` bound to its `$1..$n` placeholders.
    /// The bound statement is re-analyzed and executed in this session's transaction context, with
    /// the session user driving row-level security (so EXECUTE cannot bypass it).
    fn execute_prepared(&self, name: &str, args: &[ast::Value]) -> Result<ExecutionResult, Error> {
        let (statement, param_count) = self.prepared.lookup(name)?;
        if args.len() != param_count {
            return Err(Error::FunctionArgs(format!(
                "prepared statement \"{name}\" expects {param_count} parameter(s), got {}",
                args.len()
            )));
        }
        let bound = crate::params::substitute_values(statement, args)?;
        self.run_substituted(bound)
    }

    /// `DECLARE ... CURSOR`: run the query now (in this session's transaction context) and store its
    /// rows as a session cursor positioned before the first row. A name that is already open is
    /// refused (`42P03`), and so is a cursor without `WITH HOLD` outside a transaction (`25P01`).
    fn declare_cursor(
        &mut self,
        name: String,
        hold: bool,
        query: PhysicalPlan,
    ) -> Result<ExecutionResult, Error> {
        let in_transaction = self.current_txn.is_some();
        self.cursors.check_declare(&name, hold, in_transaction)?;
        let col_types = describe_column_types(&query);
        if matches!(query, PhysicalPlan::Select(..)) {
            // Pin the session context first: the spill threshold is the session's `work_mem`.
            self.pin_statement_context();
        }
        if let PhysicalPlan::Select(op, _) = &query
            && let Some(config) = spill::spill_config()
        {
            let rows = self.run_read(|txn| {
                let _clock = clock::enter_statement(txn);
                let _exec_ctx = eval::bind_exec_context(self.engine, txn);
                capture_cursor_rows(op, &config, self.engine, txn)
            })?;
            let declared = DeclaredCursor {
                columns: output_columns(op),
                col_types,
                rows,
                hold,
            };
            self.cursors.declare(name, declared, in_transaction);
            return Ok(ExecutionResult::CursorDeclared);
        }
        let ExecutionResult::Rows { columns, rows, .. } = self.run_within_txn(query)? else {
            return Err(Error::Internal(
                "a cursor's query did not produce a row set".to_owned(),
            ));
        };
        let declared = DeclaredCursor {
            columns,
            col_types,
            rows: CursorData::Memory(rows),
            hold,
        };
        // Outside a transaction the statement has already committed, so the cursor is settled.
        self.cursors.declare(name, declared, in_transaction);
        Ok(ExecutionResult::CursorDeclared)
    }

    /// `FETCH`: read rows from an open cursor, advancing its position.
    fn fetch_cursor(
        &mut self,
        name: &str,
        direction: ast::FetchDir,
    ) -> Result<ExecutionResult, Error> {
        let fetched = self.cursors.fetch(name, direction)?;
        Ok(ExecutionResult::Rows {
            columns: fetched.columns,
            rows: fetched.rows,
            command: RowsCommand::Fetch,
        })
    }

    /// Analyze and execute a bound statement (from `EXECUTE`) in this session's transaction context,
    /// mirroring [`run_within_txn`](Self::run_within_txn) but performing analysis inside the
    /// transaction with a user-aware catalog (RLS-correct) and enforcing READ ONLY.
    fn run_substituted(&self, stmt: ast::Statement) -> Result<ExecutionResult, Error> {
        self.pin_statement_context();
        if let Some(txn) = self.current_txn {
            let read_only = self.txn_read_only;
            run_statement_atomically(self.engine, txn, || {
                self.analyze_plan_dispatch(stmt, txn, read_only)
            })
        } else {
            // Auto-commit, so this retries its own serialization conflicts exactly as a directly
            // submitted statement does (see [`crate::retry`]). Running the same statement through
            // `EXECUTE` must not change whether it survives contention.
            let budget = crate::retry::budget(
                session_ctx::setting(crate::retry::MAX_AUTOCOMMIT_RETRIES).as_deref(),
            );
            let mut spare = (budget > 0).then(|| stmt.clone());
            let mut current = stmt;
            let mut attempt = 0_u32;
            let _ = crate::retry::take_lasting_effect(&self.temp_schema);
            loop {
                let txn = self.begin_auto()?;
                let failure = match self.analyze_plan_dispatch(current, txn, self.default_read_only)
                {
                    Ok(result) => match deferred::commit(self.engine, txn) {
                        Ok(()) => return Ok(result),
                        // A failed auto-commit fsync must roll the transaction back, not leak it
                        // Otherwise its view pins purge forever and its locks
                        // are never released.
                        Err(e) => {
                            let _ = deferred::rollback(self.engine, txn);
                            e
                        },
                    },
                    Err(err) => {
                        let _ = deferred::rollback(self.engine, txn);
                        err
                    },
                };
                if !crate::retry::is_retryable_conflict(&failure)
                    || crate::retry::take_lasting_effect(&self.temp_schema)
                {
                    return Err(failure);
                }
                let Some(next) = spare.take() else {
                    return Err(failure);
                };
                crate::cancel::check()?;
                attempt += 1;
                spare = (attempt < budget).then(|| next.clone());
                current = next;
                crate::retry::back_off(attempt);
            }
        }
    }

    /// Analyze `stmt` under `txn` (with the session-user catalog for RLS), enforce READ ONLY, then
    /// dispatch the resulting plan.
    fn analyze_plan_dispatch(
        &self,
        stmt: ast::Statement,
        txn: TxnId,
        read_only: bool,
    ) -> Result<ExecutionResult, Error> {
        let catalog = SessionCatalog::new(
            self.engine,
            txn,
            &self.current_user,
            self.search_path(),
            &self.variables,
        );
        let logical = crate::analyze(stmt, &catalog)?;
        let physical = crate::plan(logical);
        if read_only && let Some(command) = read_only::plan_refusal(&physical, self.engine) {
            return Err(read_only::refusal(command));
        }
        dispatch(physical, self.engine, txn)
    }

    /// Execute one plan, delivering any output rows to `sink` one at a time instead of collecting
    /// them into a `Vec`.
    ///
    /// A plain `SELECT` streams row-by-row through `stream_op` (bounded to a
    /// single row for a linear pipeline; a blocking top operator still materializes once but spills
    /// under `work_mem`). Every other statement runs through the ordinary [`execute`](Self::execute)
    /// path and, if it produced rows, replays them into the sink — so the observable result is
    /// identical, only the memory profile of a large `SELECT` differs.
    ///
    /// Transaction handling matches `execute`: inside an explicit transaction the statement runs in
    /// it (no commit); in auto-commit a one-statement transaction is begun, committed once the sink
    /// has consumed every row, and rolled back if the sink or execution errors.
    ///
    /// # Errors
    /// Propagates planning/storage/evaluation errors and any error returned by `sink`.
    pub fn execute_streaming(
        &mut self,
        plan: PhysicalPlan,
        sink: &mut dyn RowSink,
    ) -> Result<StreamOutcome, Error> {
        // Only a plain SELECT can stream; route everything else through the buffered path and replay
        // any rows into the sink so behaviour is identical to `execute`.
        if let PhysicalPlan::Select(op, _est) = plan {
            self.used_txn = self.current_txn;
            return crate::stack::with_statement_stack(|| self.stream_select(&op, sink));
        }
        // Capture the row shape before the plan is consumed so a replayed RETURNING set is typed.
        let types = describe_column_types(&plan);
        replay_into_sink(self.execute(plan)?, &types, None, sink)
    }

    /// Stream a `SELECT`'s rows into `sink` under the session's transaction context (auto-commit
    /// begins a one-statement transaction and commits only after every row is consumed). A `SELECT`
    /// never modifies data, so the READ ONLY guard does not apply.
    fn stream_select(
        &self,
        op: &PhysicalOperator,
        sink: &mut dyn RowSink,
    ) -> Result<StreamOutcome, Error> {
        // Pin the session context + wall clock for the statement, exactly as `run_within_txn` /
        // `dispatch` do for the buffered path.
        self.pin_statement_context();
        self.run_read(|txn| {
            let _clock = clock::enter_statement(txn);
            let _exec_ctx = eval::bind_exec_context(self.engine, txn);
            stream_select_rows(op, self.engine, txn, sink)
        })
    }

    /// Pin this session's user, settings, database and schema for the statement about to run,
    /// and the start of its open transaction block (if any) for `NOW()`.
    fn pin_statement_context(&self) {
        let current_schema = crate::current_schema_for_search_path_for(
            self.variables.get("search_path").map(String::as_str),
            || function::role_schema(self.engine, &self.current_user),
        );
        session_ctx::set_session_context(
            &self.current_user,
            &self.variables,
            &self.current_database,
            &current_schema,
            Some(&self.temp_schema_name()),
        );
        clock::pin_transaction_start(self.current_txn.map(|txn| (txn, self.txn_started_micros)));
    }

    /// Run a read-only `body` under the session's transaction context: inside an explicit
    /// transaction under its own statement mark, else in a one-statement transaction committed
    /// once `body` has finished.
    fn run_read<T>(&self, body: impl FnOnce(TxnId) -> Result<T, Error>) -> Result<T, Error> {
        if let Some(txn) = self.current_txn {
            run_statement_atomically(self.engine, txn, || body(txn))
        } else {
            let txn = self.begin_auto()?;
            match body(txn) {
                Ok(outcome) => match deferred::commit(self.engine, txn) {
                    Ok(()) => Ok(outcome),
                    // A failed auto-commit must roll the transaction back, not leak it.
                    Err(e) => {
                        let _ = deferred::rollback(self.engine, txn);
                        Err(e)
                    },
                },
                Err(err) => {
                    let _ = deferred::rollback(self.engine, txn);
                    Err(err)
                },
            }
        }
    }

    /// `SET name = value` stores the parameter; `RESET name` (value `None`) clears it, and
    /// `RESET ALL` clears every parameter this session set.
    fn set_variable(
        &mut self,
        name: String,
        value: Option<String>,
        local: bool,
    ) -> Result<ExecutionResult, Error> {
        if value.is_none() && name.eq_ignore_ascii_case("all") {
            // Inside a transaction block the wipe is itself transactional (the reference
            // engine reverts a `RESET ALL` when the transaction aborts).
            if self.current_txn.is_some() {
                for (key, old) in &self.variables {
                    self.txn_gucs
                        .backup
                        .entry(key.clone())
                        .or_insert_with(|| Some(old.clone()));
                    self.txn_gucs.pending.insert(key.clone(), None);
                }
            }
            self.variables.clear();
            self.current_schema = crate::current_schema_for_search_path(None);
            return Ok(ExecutionResult::VariableSet);
        }
        session_ctx::check_settable_parameter(&name)?;
        // A parameter name is case-insensitive, so store it folded — the engine reads its own
        // parameters by their lower-case names, and a quoted `"TimeZone"` must reach the same slot.
        let mut name = name;
        name.make_ascii_lowercase();
        if name == "transaction_read_only" {
            return self.set_transaction_read_only(value.as_deref());
        }
        // Each value is checked, and brought to the form `SHOW` reports, at SET time, so a typo is
        // refused rather than stored and silently ignored (shared with the wire server).
        let value = value
            .map(|v| session_ctx::canonical_setting_value(&name, &v))
            .transpose()?;
        let is_search_path = name == "search_path";
        if self.current_txn.is_some() {
            // Record the pre-transaction value once per variable; a plain (session-scoped)
            // assignment also records the value that survives `COMMIT`. `SET LOCAL` only
            // changes the live value — both paths revert on `ROLLBACK`.
            self.txn_gucs
                .backup
                .entry(name.clone())
                .or_insert_with(|| self.variables.get(&name).cloned());
            if !local {
                self.txn_gucs.pending.insert(name.clone(), value.clone());
            }
        } else if local {
            // `SET LOCAL` outside a transaction block has no effect (the reference engine
            // warns and applies nothing; this engine sends no sub-error messages), but an
            // application's parameter it names is defined from then on.
            if let Some(empty) = session_ctx::unset_parameter_value(&name) {
                self.variables.entry(name).or_insert(empty);
            }
            return Ok(ExecutionResult::VariableSet);
        }
        // An application's own parameter stays defined, empty, once reset.
        match value.or_else(|| session_ctx::unset_parameter_value(&name)) {
            Some(v) => {
                self.variables.insert(name, v);
            },
            None => {
                self.variables.remove(&name);
            },
        }
        // `SET search_path = …` / `RESET search_path` moves the session's current schema: an
        // unqualified name is created in, and resolved through, this schema (then `public`).
        if is_search_path {
            self.current_schema = crate::current_schema_for_search_path(
                self.variables.get("search_path").map(String::as_str),
            );
        }
        self.sync_default_read_only();
        Ok(ExecutionResult::VariableSet)
    }

    /// `SET transaction_read_only`: the open transaction's mode, so setting it is `SET TRANSACTION
    /// READ ONLY | READ WRITE`; outside a transaction it has nothing to set, and it cannot be reset.
    fn set_transaction_read_only(&mut self, value: Option<&str>) -> Result<ExecutionResult, Error> {
        let Some(v) = value else {
            return Err(Error::Coded {
                message: "parameter \"transaction_read_only\" cannot be reset".to_owned(),
                sqlstate: "0A000",
            });
        };
        let read_only = session_ctx::canonicalize_bool_setting("transaction_read_only", v)? == "on";
        if self.current_txn.is_some() {
            self.set_transaction(TxnCharacteristics {
                isolation: None,
                read_only: Some(read_only),
            })?;
        }
        Ok(ExecutionResult::VariableSet)
    }

    /// Take the session's default access mode from its `default_transaction_read_only`.
    fn sync_default_read_only(&mut self) {
        self.default_read_only = self
            .variables
            .get("default_transaction_read_only")
            .is_some_and(|v| v == "on");
    }

    /// `SHOW name` reports the variable's current value as a single row. An explicit `SET` wins;
    /// otherwise a well-known read-only/session GUC reports an honest built-in default (so e.g.
    /// `SHOW server_version` / `SHOW transaction_isolation` return useful values to client tooling
    /// instead of an empty string); any other unset variable still reads back as the empty string.
    fn show_variable(&self, name: &str) -> ExecutionResult {
        let value = self
            .variables
            .get(name)
            .filter(|_| !crate::is_reserved_setting(name))
            .cloned()
            .or_else(|| self.builtin_guc_default(name))
            .unwrap_or_default();
        ExecutionResult::Rows {
            columns: vec![name.to_owned()],
            rows: vec![vec![ast::Value::Text(value)]],
            command: RowsCommand::Select,
        }
    }

    /// Built-in default for a well-known GUC that the user has not explicitly `SET`. Names arrive
    /// folded (lower-case) from the parser. `transaction_isolation` reflects the session's current
    /// default level (resolved here); every other default is a shared constant resolved by
    /// [`session_ctx::builtin_guc_static_default`] (so `SHOW` and `current_setting` agree). Returns
    /// `None` for an unknown variable, leaving the empty-string fallback in place.
    fn builtin_guc_default(&self, name: &str) -> Option<String> {
        match name {
            "transaction_isolation" | "default_transaction_isolation" => {
                Some(isolation_guc_text(self.default_isolation).to_owned())
            },
            "transaction_read_only" => {
                let read_only = if self.current_txn.is_some() {
                    self.txn_read_only
                } else {
                    self.default_read_only
                };
                Some(if read_only { "on" } else { "off" }.to_owned())
            },
            // A memory/timeout GUC read after a `RESET` (or never set) reports its effective default
            // rather than an empty string — the same values the wire `SHOW` path reports.
            "work_mem" => Some(ops::format_work_mem(ops::reported_work_mem())),
            "statement_timeout" => Some("0".to_owned()),
            "max_autocommit_retries" => Some(crate::retry::default_retries().to_string()),
            _ => session_ctx::builtin_guc_static_default(name).map(ToOwned::to_owned),
        }
    }

    fn savepoint(&mut self, name: &str) -> Result<ExecutionResult, Error> {
        let txn = self.active_txn("SAVEPOINT")?;
        deferred::savepoint(self.engine, txn, name)?;
        self.cursors.note_savepoint(name);
        Ok(ExecutionResult::SavepointCreated)
    }

    fn rollback_to_savepoint(&mut self, name: &str) -> Result<ExecutionResult, Error> {
        let txn = self.active_txn("ROLLBACK TO SAVEPOINT")?;
        deferred::rollback_to(self.engine, txn, name)
            .map_err(|e| deferred::savepoint_error(e, name))?;
        self.cursors.note_rollback_to(name);
        Ok(ExecutionResult::RolledBackToSavepoint)
    }

    fn release_savepoint(&mut self, name: &str) -> Result<ExecutionResult, Error> {
        let txn = self.active_txn("RELEASE SAVEPOINT")?;
        deferred::release_savepoint(self.engine, txn, name)
            .map_err(|e| deferred::savepoint_error(e, name))?;
        self.cursors.note_release(name);
        Ok(ExecutionResult::SavepointReleased)
    }

    /// The active explicit transaction, or an error naming the `stmt` that requires one.
    /// Savepoints only make sense inside `BEGIN ... COMMIT/ROLLBACK`.
    fn active_txn(&self, stmt: &str) -> Result<TxnId, Error> {
        self.current_txn.ok_or_else(|| {
            Error::NoActiveTransaction(format!("{stmt} without an active transaction"))
        })
    }

    /// Settle the transaction-scoped parameter state at transaction end. On `COMMIT` a variable
    /// whose last write was session-scoped (plain `SET`/`RESET`) keeps that value and everything
    /// `SET LOCAL` left reverts to its pre-transaction value; on `ROLLBACK` every touched
    /// variable reverts.
    fn end_txn_gucs(&mut self, committed: bool) {
        if self.txn_gucs.backup.is_empty() {
            self.txn_gucs.pending.clear();
            return;
        }
        let backup = std::mem::take(&mut self.txn_gucs.backup);
        let pending = std::mem::take(&mut self.txn_gucs.pending);
        for (name, original) in backup {
            let settled = if committed {
                pending.get(&name).cloned().unwrap_or(original)
            } else {
                original
            };
            match settled.or_else(|| session_ctx::unset_parameter_value(&name)) {
                Some(v) => {
                    self.variables.insert(name, v);
                },
                None => {
                    self.variables.remove(&name);
                },
            }
        }
        self.current_schema = crate::current_schema_for_search_path(
            self.variables.get("search_path").map(String::as_str),
        );
        self.sync_default_read_only();
    }

    /// Begin the one-statement transaction of an auto-committed statement: at the session's
    /// default isolation, and read-only when the session's default is.
    fn begin_auto(&self) -> Result<TxnId, Error> {
        let txn = self.engine.begin(self.default_isolation)?;
        read_only::set_read_only(self.engine, txn, self.default_read_only);
        Ok(txn)
    }

    fn begin(&mut self, characteristics: TxnCharacteristics) -> Result<ExecutionResult, Error> {
        if self.current_txn.is_some() {
            return Err(Error::ActiveTransaction(
                "nested BEGIN; already inside a transaction".to_owned(),
            ));
        }
        self.txn_gucs.backup.clear();
        self.txn_gucs.pending.clear();
        // Explicit BEGIN characteristics win; otherwise fall back to the session defaults.
        let isolation = characteristics.isolation.unwrap_or(self.default_isolation);
        let read_only = characteristics.read_only.unwrap_or(self.default_read_only);
        let txn = self.engine.begin(isolation)?;
        read_only::set_read_only(self.engine, txn, read_only);
        self.current_txn = Some(txn);
        self.txn_read_only = read_only;
        self.txn_started_micros = clock::wall_clock_micros();
        Ok(ExecutionResult::TransactionBegun)
    }

    /// Record that the open transaction has run `plan`, unless `plan` only sets characteristics:
    /// after that `SET TRANSACTION` is refused.
    const fn note_statement(&mut self, plan: &PhysicalPlan) {
        if !matches!(
            plan,
            PhysicalPlan::SetTransaction(_) | PhysicalPlan::SetSessionCharacteristics(_)
        ) {
            self.used_txn = self.current_txn;
        }
    }

    /// `SET TRANSACTION`: configure the open transaction before its first statement. The engine
    /// fixes isolation at BEGIN, so the still-empty engine transaction is replaced by one with the
    /// requested level (nothing has run, so the two cannot be told apart). After a statement it is
    /// refused (`25001`); outside a transaction there is nothing to configure (`25P01`), and
    /// `SET SESSION CHARACTERISTICS` is the form that sets later transactions' defaults.
    fn set_transaction(
        &mut self,
        characteristics: TxnCharacteristics,
    ) -> Result<ExecutionResult, Error> {
        let Some(txn) = self.current_txn else {
            return Err(Error::NoActiveTransaction(
                "SET TRANSACTION can only be used inside a transaction; use SET SESSION \
                 CHARACTERISTICS AS TRANSACTION to change the session's default"
                    .to_owned(),
            ));
        };
        if self.used_txn == Some(txn) {
            return Err(Error::ActiveTransaction(
                "SET TRANSACTION must run before the transaction's first statement".to_owned(),
            ));
        }
        if let Some(isolation) = characteristics.isolation {
            deferred::rollback(self.engine, txn)?;
            self.current_txn = None;
            let fresh = self.engine.begin(isolation)?;
            read_only::set_read_only(self.engine, fresh, self.txn_read_only);
            self.current_txn = Some(fresh);
        }
        if let Some(read_only) = characteristics.read_only {
            self.txn_read_only = read_only;
            if let Some(txn) = self.current_txn {
                read_only::set_read_only(self.engine, txn, read_only);
            }
        }
        Ok(ExecutionResult::TransactionCharacteristicsSet)
    }

    /// `SET SESSION CHARACTERISTICS AS TRANSACTION`: the defaults later transactions begin with.
    /// The open transaction, if any, keeps its own.
    fn set_session_characteristics(
        &mut self,
        characteristics: TxnCharacteristics,
    ) -> ExecutionResult {
        if let Some(isolation) = characteristics.isolation {
            self.default_isolation = isolation;
        }
        if let Some(read_only) = characteristics.read_only {
            self.variables.insert(
                "default_transaction_read_only".to_owned(),
                if read_only { "on" } else { "off" }.to_owned(),
            );
            self.default_read_only = read_only;
        }
        ExecutionResult::TransactionCharacteristicsSet
    }

    /// The characteristics `AND CHAIN` gives the next transaction: those of `txn`, the one ending.
    fn chained_characteristics(&self, txn: TxnId) -> TxnCharacteristics {
        TxnCharacteristics {
            isolation: Some(
                self.engine
                    .txn_isolation(txn)
                    .unwrap_or(self.default_isolation),
            ),
            read_only: Some(self.txn_read_only),
        }
    }

    /// `COMMIT`, and with `chain` (`COMMIT AND CHAIN`) a new transaction begun at once with the
    /// isolation level and access mode of the one committed. A commit that fails chains nothing.
    fn commit(&mut self, chain: bool) -> Result<ExecutionResult, Error> {
        let txn = self.current_txn.ok_or_else(|| {
            let what = if chain { "COMMIT AND CHAIN" } else { "COMMIT" };
            Error::NoActiveTransaction(format!("{what} without an active transaction"))
        })?;
        let next = chain.then(|| self.chained_characteristics(txn));
        self.current_txn = None;
        // A failed COMMIT (e.g. a failed group fsync) must NOT leak the transaction: roll it back so
        // the engine releases it and its locks and purge is not blocked forever
        // `current_txn` is already cleared, so the session returns to
        // auto-commit either way.
        if let Err(e) = deferred::commit(self.engine, txn) {
            let _ = deferred::rollback(self.engine, txn);
            self.txn_read_only = false;
            self.end_txn_gucs(false);
            self.cursors.end_transaction(false);
            return Err(e);
        }
        self.txn_read_only = false;
        self.end_txn_gucs(true);
        self.cursors.end_transaction(true);
        if let Some(next) = next {
            self.begin(next)?;
        }
        Ok(ExecutionResult::TransactionCommitted)
    }

    /// `ROLLBACK`, and with `chain` (`ROLLBACK AND CHAIN`) a new transaction begun at once with the
    /// isolation level and access mode of the one rolled back.
    fn rollback(&mut self, chain: bool) -> Result<ExecutionResult, Error> {
        let txn = self.current_txn.ok_or_else(|| {
            let what = if chain {
                "ROLLBACK AND CHAIN"
            } else {
                "ROLLBACK"
            };
            Error::NoActiveTransaction(format!("{what} without an active transaction"))
        })?;
        let next = chain.then(|| self.chained_characteristics(txn));
        self.current_txn = None;
        // The cursors close with the transaction even if the engine reports a failed rollback:
        // the session leaves the transaction either way.
        self.cursors.end_transaction(false);
        deferred::rollback(self.engine, txn)?;
        self.txn_read_only = false;
        self.end_txn_gucs(false);
        if let Some(next) = next {
            self.begin(next)?;
        }
        Ok(ExecutionResult::TransactionRolledBack)
    }

    /// `PREPARE TRANSACTION 'gid'`: the open transaction becomes a prepared transaction owned by the
    /// session user, and the session returns to auto-commit whether or not it succeeds (a refused
    /// prepare rolls the transaction back, as the standard has it).
    fn prepare_transaction(&mut self, gid: &str) -> Result<ExecutionResult, Error> {
        let txn = self.current_txn.take().ok_or_else(|| {
            Error::NoActiveTransaction(
                "PREPARE TRANSACTION can only be used in transaction blocks".to_owned(),
            )
        })?;
        self.txn_read_only = false;
        let prepared = if self.cursors.has_pending_hold() {
            let _ = deferred::rollback(self.engine, txn);
            Err(crate::two_phase::session_refusal(
                "declared a cursor WITH HOLD",
            ))
        } else {
            crate::two_phase::prepare(
                self.engine,
                txn,
                gid,
                &self.current_user,
                &self.current_database,
            )
        };
        let kept = prepared.is_ok();
        self.end_txn_gucs(kept);
        self.cursors.end_transaction(kept);
        prepared
    }

    /// `COMMIT PREPARED` / `ROLLBACK PREPARED`: refused inside a transaction block (`25001`).
    fn finish_prepared(&self, gid: &str, commit: bool) -> Result<ExecutionResult, Error> {
        if self.current_txn.is_some() {
            return Err(Error::ActiveTransaction(format!(
                "{} PREPARED cannot run inside a transaction block",
                if commit { "COMMIT" } else { "ROLLBACK" }
            )));
        }
        crate::two_phase::finish(self.engine, gid, commit, &self.current_user)
    }

    fn run_within_txn(&self, plan: PhysicalPlan) -> Result<ExecutionResult, Error> {
        // Pin this session's user and settings for the statement so every CURRENT_USER /
        // SESSION_USER / current_setting() it contains observes the same snapshot (statement
        // stability, mirroring the wall clock), and the transaction start `NOW()` reads.
        self.pin_statement_context();
        // Enforce READ ONLY: reject data-modifying statements. Inside an explicit
        // transaction the flag is the one captured at BEGIN; in auto-commit it is the session
        // default carried by `SET TRANSACTION`.
        let read_only = if self.current_txn.is_some() {
            self.txn_read_only
        } else {
            self.default_read_only
        };
        if read_only && let Some(command) = read_only::plan_refusal(&plan, self.engine) {
            return Err(read_only::refusal(command));
        }
        if let Some(txn) = self.current_txn {
            // Inside an explicit transaction: run the statement under its own snapshot and
            // savepoint, do *not* commit. On error the statement's partial writes are undone and
            // the transaction stays open so the caller can choose ROLLBACK (standard SQL).
            run_statement_atomically(self.engine, txn, || dispatch(plan, self.engine, txn))
        } else {
            // Auto-commit: one transaction per statement, at the session default isolation — its
            // `begin` already takes a fresh snapshot, so it needs no `begin_statement`.
            //
            // Concurrency control here is optimistic, so two sessions writing the same row make one
            // of them fail with a serialization conflict instead of queueing. For a *single*
            // statement in auto-commit that failure need not reach the client: nothing was
            // committed, the statement has no intermediate state the application observed, and
            // re-running it is exactly what a client retry loop would do. Doing it here is free of
            // the hazard the same retry would carry inside `BEGIN…COMMIT`, where a statement may
            // follow others whose results the application already acted on — that branch is above
            // and never reaches this code.
            let budget = crate::retry::budget(
                session_ctx::setting(crate::retry::MAX_AUTOCOMMIT_RETRIES).as_deref(),
            );
            let mut attempt = 0_u32;
            // `dispatch` consumes the plan, so a retry needs a spare copy of it. The spare is made
            // only while a further attempt is still possible: a session with retries switched off
            // clones nothing at all, and one with them on stops cloning on its final attempt. Its
            // absence is also what "out of attempts" means below, so the budget is enforced in one
            // place rather than by a counter that could drift from it.
            let mut spare = (budget > 0).then(|| plan.clone());
            let mut current = plan;
            let _ = crate::retry::take_lasting_effect(&self.temp_schema);
            loop {
                // A re-attempt reports only its own notices, not the abandoned attempt's.
                crate::notice::clear();
                let txn = self.begin_auto()?;
                let failure = match dispatch(current, self.engine, txn) {
                    Ok(result) => match deferred::commit(self.engine, txn) {
                        Ok(()) => return Ok(result),
                        // A failed auto-commit fsync must roll the transaction back, not leak it
                        // Otherwise its view pins purge forever and its locks
                        // are never released.
                        Err(e) => {
                            let _ = deferred::rollback(self.engine, txn);
                            e
                        },
                    },
                    Err(err) => {
                        let _ = deferred::rollback(self.engine, txn);
                        err
                    },
                };
                // A failure re-running cannot resolve, or one there is no attempt left for: report
                // it exactly as it arrived. A `40001` that outlives the budget still reaches the
                // client as `40001`, so an application's own retry loop is not deprived of it. Nor
                // is an attempt run again that did something a rollback does not undo.
                if !crate::retry::is_retryable_conflict(&failure)
                    || crate::retry::take_lasting_effect(&self.temp_schema)
                {
                    return Err(failure);
                }
                let Some(next) = spare.take() else {
                    return Err(failure);
                };
                // A statement that is out of time, or that the client asked to cancel, must not keep
                // retrying: the cancel token is checked between attempts (and before sleeping) so a
                // `statement_timeout` bounds the whole retry sequence rather than each attempt, and
                // a cancel request is honoured within one back-off instead of the full budget.
                crate::cancel::check()?;
                attempt += 1;
                spare = (attempt < budget).then(|| next.clone());
                current = next;
                crate::retry::back_off(attempt);
            }
        }
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if let Some(txn) = self.current_txn.take() {
            // Best-effort rollback: a session dropped mid-transaction would
            // otherwise leak the txn inside the engine.
            let _ = deferred::rollback(self.engine, txn);
        }
        // Release any advisory locks this session held, so they never outlive it. Keyed by the
        // session's temporary-schema name, the same token the lock functions use.
        let session = self.temp_schema_name();
        advisory::unlock_all(&session);
        let _ = crate::retry::take_lasting_effect(&session);
    }
}

/// The savepoint every statement runs under while its transaction is open. A NUL byte keeps it
/// apart from any name SQL can spell, so a client's `ROLLBACK TO` / `RELEASE` never reaches it.
const STATEMENT_SAVEPOINT: &str = "\0statement";

thread_local! {
    /// Nesting depth of [`run_statement_atomically`] on this thread. Only the outermost level owns
    /// the statement savepoint: a body that re-enters an entry point (a procedure body running its
    /// statements, a script) must not replace the outer mark with its own, or the outer release
    /// would find it gone.
    static STATEMENT_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// One level of [`STATEMENT_DEPTH`], released on drop. Unwinding releases it too: the wire server
/// runs statements on pooled threads that outlive a panicking task, and a level left behind
/// would silently turn every later statement on that thread into a nested one with no savepoint.
struct StatementDepthGuard {
    /// Whether this level is the thread's outermost statement, the one that owns the savepoint.
    outermost: bool,
}

impl StatementDepthGuard {
    fn enter() -> Self {
        let outermost = STATEMENT_DEPTH.with(|depth| {
            let current = depth.get();
            depth.set(current + 1);
            current == 0
        });
        Self { outermost }
    }
}

impl Drop for StatementDepthGuard {
    fn drop(&mut self) {
        STATEMENT_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// The current statement nesting depth on this thread, for the unwind-safety test.
#[cfg(test)]
fn statement_depth() -> u32 {
    STATEMENT_DEPTH.with(std::cell::Cell::get)
}

/// The statement savepoint while its statement runs. Disarmed once the statement has returned
/// (its outcome is then handled explicitly); still armed when the statement unwinds, in which
/// case dropping it undoes and forgets the mark, so a panicking statement leaves neither its
/// partial writes nor a stray savepoint on the transaction.
struct StatementMark<'a> {
    engine: &'a dyn StorageEngine,
    txn: TxnId,
    armed: bool,
}

impl Drop for StatementMark<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = deferred::rollback_to(self.engine, self.txn, STATEMENT_SAVEPOINT);
            let _ = deferred::release_savepoint(self.engine, self.txn, STATEMENT_SAVEPOINT);
        }
    }
}

/// Take the shared table lock every row write of `table` takes, before the statement evaluates
/// anything. A transaction that is changing the table's definition holds it exclusively, so the
/// write fails at once with a serialization conflict (`40001`) instead of running defaults,
/// constraints or triggers against a definition that may still change, and the shared lock then
/// keeps such a change off the table until this transaction ends.
fn claim_write_target(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: nusadb_core::TableId,
) -> Result<(), Error> {
    Ok(engine.lock_table(txn, table, nusadb_core::engine::TableLockMode::AccessShare)?)
}

/// Run one statement atomically inside `txn`: refresh the statement snapshot, mark a savepoint,
/// and when the statement fails roll the transaction back to that mark before returning the
/// error. A refused statement then leaves nothing behind — no heap rows, index entries, trigger
/// side effects or maintained view rows from the part that ran before the failure — while the
/// transaction itself stays open for the caller to continue or roll back. On success the mark is
/// released, so the savepoint stack the client manages is exactly as it left it.
///
/// Only the outermost level on a thread owns the mark. A statement re-entered from inside another
/// (a procedure or script body, a `COPY` of a query) runs under the outer mark: its failure either
/// propagates and is undone with the outer statement, or is caught by a script `EXCEPTION` block,
/// which keeps its own savepoint and rolls the body back itself.
fn run_statement_atomically<T>(
    engine: &dyn StorageEngine,
    txn: TxnId,
    body: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    let level = StatementDepthGuard::enter();
    engine.begin_statement(txn)?;
    deferred::new_statement();
    if !level.outermost {
        return body();
    }
    deferred::savepoint(engine, txn, STATEMENT_SAVEPOINT)?;
    let mut mark = StatementMark {
        engine,
        txn,
        armed: true,
    };
    let outcome = body();
    mark.armed = false;
    match outcome {
        Ok(value) => {
            deferred::release_savepoint(engine, txn, STATEMENT_SAVEPOINT)?;
            Ok(value)
        },
        Err(error) => {
            // The statement's own error is the one to report. Should the undo itself fail, the
            // transaction is no worse than before this mark existed and the caller still learns
            // the statement failed; a real undo failure is logged so it is never silent, while a
            // transaction the engine has already ended has nothing left to undo.
            match deferred::rollback_to(engine, txn, STATEMENT_SAVEPOINT) {
                Ok(()) | Err(nusadb_core::Error::UnknownTransaction { .. }) => {},
                Err(undo) => {
                    tracing::warn!(error = %undo, "could not undo a failed statement's writes");
                },
            }
            if let Err(release) = deferred::release_savepoint(engine, txn, STATEMENT_SAVEPOINT) {
                tracing::debug!(error = %release, "statement savepoint release failed");
            }
            Err(error)
        },
    }
}

/// Whether a plan modifies data or schema: what `EXPLAIN ANALYZE` refuses to run.
///
/// Only pure reads count as reads: `SELECT`, set operations, `EXPLAIN` and `LOCK TABLE`.
/// Everything else (DML, DDL, `VACUUM`, `ANALYZE`, `COMMENT`) counts as a write.
const fn plan_modifies_data(plan: &PhysicalPlan) -> bool {
    !matches!(
        plan,
        PhysicalPlan::Select(..)
            | PhysicalPlan::SetOperation(_)
            | PhysicalPlan::Explain(..)
            | PhysicalPlan::LockTable { .. }
    )
}

/// Stream a `SELECT` operator's output rows into `sink`. Emits the column names once,
/// then pulls rows one at a time from [`stream_op`](stream::stream_op) — which streams the linear
/// pipeline truly and materializes only an inherently blocking top operator (which spills under
/// `work_mem`). Yields exactly the rows the buffered `run_select` would, in the same order.
///
/// # Errors
/// Propagates evaluation/storage errors from producing rows and any error returned by `sink`.
fn stream_select_rows(
    op: &PhysicalOperator,
    engine: &dyn StorageEngine,
    txn: TxnId,
    sink: &mut dyn RowSink,
) -> Result<StreamOutcome, Error> {
    crate::stack::with_statement_stack(|| stream_select_rows_on_stack(op, engine, txn, sink))
}

/// [`stream_select_rows`], on the statement's stack.
fn stream_select_rows_on_stack(
    op: &PhysicalOperator,
    engine: &dyn StorageEngine,
    txn: TxnId,
    sink: &mut dyn RowSink,
) -> Result<StreamOutcome, Error> {
    let columns = output_columns(op);
    if sink.wants_origins() {
        let origins = describe::query_column_origins(op, engine, txn)?;
        sink.columns_described(&columns, &output_column_types(op), &origins)?;
    } else {
        sink.columns_typed(&columns, &output_column_types(op))?;
    }
    let mut source = stream::stream_op(op, engine, txn)?;
    let mut count = 0;
    while let Some(row) = source.try_next()? {
        sink.row(&row)?;
        count += 1;
    }
    Ok(StreamOutcome::Rows {
        columns,
        count,
        command: RowsCommand::Select,
    })
}

/// The routines a `DROP FUNCTION` / `DROP PROCEDURE` names, for `EXPLAIN`.
fn routine_names(routines: &[crate::planner::RoutineTarget]) -> String {
    routines
        .iter()
        .map(function::routine_display)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Monotonic id for cursor spill file names (process-local uniqueness; not persisted).
static CURSOR_SPILL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A cursor's rows, pulled from `op` as a stream: held in memory while they fit the budget, else
/// written to a spill file a `FETCH` reads back by position.
///
/// # Errors
/// Propagates evaluation, storage and spill-file errors.
fn capture_cursor_rows(
    op: &PhysicalOperator,
    config: &spill::SpillConfig,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<CursorData, Error> {
    let mut source = stream::stream_op(op, engine, txn)?;
    let mut budget = spill::MemBudget::new(config.threshold_bytes);
    let mut held = Vec::new();
    let overflow = loop {
        match source.try_next()? {
            Some(row) if budget.admit(&row) => held.push(row),
            Some(row) => break row,
            None => return Ok(CursorData::Memory(held)),
        }
    };
    let seq = CURSOR_SPILL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut writer = spill::RandomSpillWriter::create(
        &config.dir,
        &format!("nusadb-spill-cursor-{}-{seq}", std::process::id()),
    )?;
    for row in held.iter().chain(std::iter::once(&overflow)) {
        writer.write_row(row)?;
    }
    drop(held);
    let mut written = 0usize;
    while let Some(row) = source.try_next()? {
        writer.write_row(&row)?;
        written += 1;
        if written.is_multiple_of(1024) {
            crate::cancel::check()?;
        }
    }
    Ok(CursorData::Spilled(writer.finish()?))
}

fn dispatch(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    crate::stack::with_statement_stack(|| dispatch_on_stack(plan, engine, txn))
}

/// [`dispatch`], on the statement's stack.
fn dispatch_on_stack(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    crate::stack::check()?;
    // A read-only transaction refuses a write wherever the statement comes from: the client, or a
    // routine, trigger or `DO` body run inside it.
    read_only::check_plan(&plan, engine, txn)?;
    // Pin the clock for this statement so every NOW()/CURRENT_TIMESTAMP/STATEMENT_TIMESTAMP() it
    // contains observes the same instants. A nested dispatch (a `Batch` child, a trigger, a
    // procedure or function body) keeps the outer statement's clock.
    let _clock = clock::enter_statement(txn);
    // Pin the engine + transaction so a NusaScript function call reached by the evaluator can run its
    // body against them. `dispatch` is the primitive every non-streaming path reaches (the streaming
    // SELECT path binds it separately); it is re-entered for `Batch` desugars and nested trigger /
    // procedure / DO / function bodies, which re-bind the same context and restore it on return.
    let _exec_ctx = eval::bind_exec_context(engine, txn);
    // A statement other than a plain data write may change the partition tree or a table's
    // constraints: what the global-key cache learned is not reused after it.
    let changes_definitions = !matches!(
        plan,
        PhysicalPlan::Insert(_)
            | PhysicalPlan::Update(_)
            | PhysicalPlan::Delete(_)
            | PhysicalPlan::Merge(_)
            | PhysicalPlan::Select(..)
            | PhysicalPlan::SetOperation(_)
            | PhysicalPlan::Batch(_)
            | PhysicalPlan::Explain(..)
            | PhysicalPlan::SetVariable { .. }
            | PhysicalPlan::ShowVariable(_)
            | PhysicalPlan::ShowTables
            | PhysicalPlan::ShowColumns(_)
            | PhysicalPlan::SetRole(_)
            | PhysicalPlan::SetConstraints(_)
            | PhysicalPlan::LockTable { .. }
    );
    // The keys the statement writes under a unique key enforced across partitions are checked
    // when it finishes (`global_unique`).
    let access = temp_schemas::plan_access(&plan);
    let drops = drops_with_notices(&plan);
    // The stored definitions the statement makes, replaces or drops: what they call is recorded
    // once it has run.
    let touched = routine_deps::touched_by(&plan, engine, txn);
    let run = |plan| {
        let result = dispatch_plan(plan, engine, txn)?;
        routine_deps::after_statement(&touched, engine, txn)?;
        Ok(result)
    };
    let outcome = global_unique::statement(engine, txn, || {
        temp_schemas::with_access(access, || {
            if drops {
                notices_once_done(|| run(plan))
            } else {
                run(plan)
            }
        })
    });
    if changes_definitions {
        global_unique::invalidate();
    }
    outcome
}

/// Whether `plan` is a drop that may name, in notices, objects it drops with what it drops: a
/// `DROP TABLE`, `DROP VIEW` or `DROP SCHEMA`, an `ALTER TABLE` (which drops what a dropped column
/// takes with it), or several of them.
const fn drops_with_notices(plan: &PhysicalPlan) -> bool {
    matches!(
        plan,
        PhysicalPlan::DropTable(_)
            | PhysicalPlan::DropView(_)
            | PhysicalPlan::DropSchema(_)
            | PhysicalPlan::AlterTable(_)
            | PhysicalPlan::Batch(_)
    )
}

/// Run `drop`, holding back the notices it raises until it is done: a drop refused part of the way
/// (by a conflict with another transaction, say) names none of the objects it did not drop after
/// all. The notices raised before it keep their place in front.
fn notices_once_done<T>(drop: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    let earlier = crate::notice::take_buffer();
    let outcome = drop();
    let raised = crate::notice::take_buffer();
    if outcome.is_ok() {
        crate::notice::restore(raised);
    }
    crate::notice::restore(earlier);
    outcome
}

/// Run one statement of a routine body: a procedure, a `DO` block, a NusaScript function or a
/// trigger. A routine runs inside the transaction of the statement that invoked it and has no
/// session of its own, so a statement that ends or nests that transaction, or reads or changes
/// per-connection state, is refused with `0A000` before anything runs. The statement that invoked
/// the routine then fails as a whole, so none of the body's earlier writes survive it.
pub(super) fn dispatch_routine_statement(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    if let Some(refusal) = routine_refusal(&plan) {
        return Err(Error::Unsupported(refusal));
    }
    dispatch(plan, engine, txn)
}

/// Why `plan` cannot run inside a routine body, or `None` when it can.
fn routine_refusal(plan: &PhysicalPlan) -> Option<String> {
    let transaction_control = match plan {
        PhysicalPlan::BeginTransaction(_) => "BEGIN",
        PhysicalPlan::Commit { .. } => "COMMIT",
        PhysicalPlan::Rollback { .. } => "ROLLBACK",
        PhysicalPlan::PrepareTransaction(_) => "PREPARE TRANSACTION",
        PhysicalPlan::CommitPrepared(_) => "COMMIT PREPARED",
        PhysicalPlan::RollbackPrepared(_) => "ROLLBACK PREPARED",
        PhysicalPlan::SetTransaction(_) => "SET TRANSACTION",
        PhysicalPlan::SetSessionCharacteristics(_) => "SET SESSION CHARACTERISTICS",
        PhysicalPlan::Savepoint(_) => "SAVEPOINT",
        PhysicalPlan::RollbackToSavepoint(_) => "ROLLBACK TO SAVEPOINT",
        PhysicalPlan::ReleaseSavepoint(_) => "RELEASE SAVEPOINT",
        _ => {
            let session_state = match plan {
                PhysicalPlan::SetVariable { .. } => "SET",
                PhysicalPlan::ShowVariable(_) => "SHOW",
                PhysicalPlan::Prepare { .. } => "PREPARE",
                PhysicalPlan::Execute { .. } => "EXECUTE",
                PhysicalPlan::Deallocate(_) => "DEALLOCATE",
                PhysicalPlan::DeclareCursor { .. } => "DECLARE CURSOR",
                PhysicalPlan::FetchCursor { is_move: true, .. } => "MOVE",
                PhysicalPlan::FetchCursor { .. } => "FETCH",
                PhysicalPlan::CloseCursor(_) => "CLOSE",
                _ => return None,
            };
            return Some(format!(
                "{session_state} inside a procedure, function, trigger or DO block; it works on \
                 the connection's own state, which a routine body does not have"
            ));
        },
    };
    Some(format!(
        "{transaction_control} inside a procedure, function, trigger or DO block; a routine runs \
         in the transaction of the statement that called it, so end or nest that transaction \
         outside the routine"
    ))
}

/// The body of [`dispatch`]: run one plan.
#[allow(
    clippy::too_many_lines,
    reason = "one flat arm per PhysicalPlan variant; length tracks the plan grammar, not complexity"
)]
fn dispatch_plan(
    plan: PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    match plan {
        // The multi-object DDL desugar: children run in order within this same statement
        // transaction (so `DROP TABLE a, b` is atomic); the first error aborts the rest and
        // the last child's result is the statement's.
        PhysicalPlan::Batch(children) => {
            // An index the list names twice (`DROP INDEX i, public.i`) is dropped once: each name
            // is resolved before any is dropped, and a later name of an index already named is
            // passed over.
            let mut named: Vec<(String, String)> = Vec::new();
            let mut skip = Vec::with_capacity(children.len());
            for child in &children {
                let key = match child {
                    PhysicalPlan::DropIndex(p) => {
                        comment::resolve_index(engine, txn, p.schema.as_deref(), &p.name)?
                            .map(|(schema, _)| (schema, p.name.clone()))
                    },
                    _ => None,
                };
                skip.push(key.as_ref().is_some_and(|k| named.contains(k)));
                named.extend(key);
            }
            let mut last = None;
            for (child, skipped) in children.into_iter().zip(skip) {
                if !skipped {
                    last = Some(dispatch(child, engine, txn)?);
                }
            }
            last.ok_or_else(|| Error::Internal("empty statement batch".to_owned()))
        },
        PhysicalPlan::CreateTable(p) => run_create_table(p, engine, txn),
        PhysicalPlan::CreateTableAs(p) => run_create_table_as(&p, engine, txn),
        PhysicalPlan::DropTable(p) => run_drop_table(&p, engine, txn),
        PhysicalPlan::CreateMaterializedView(p) => run_create_materialized_view(p, engine, txn),
        PhysicalPlan::CreateView(p) => run_create_view(&p, engine, txn),
        PhysicalPlan::DropView(p) => {
            let found = check_drop_view(&p, engine, txn)?;
            drop_view(&p, engine, txn, Readers::Check, found)
        },
        PhysicalPlan::CreateEnum(p) => run_create_enum(&p, engine, txn),
        PhysicalPlan::DropType(p) => run_drop_type(&p, engine, txn),
        PhysicalPlan::CreateComposite(p) => run_create_composite(&p, engine, txn),
        PhysicalPlan::CreateDomain(p) => run_create_domain(&p, engine, txn),
        PhysicalPlan::DropDomain(p) => run_drop_domain(&p, engine, txn),
        PhysicalPlan::AlterOwner(p) => alter_owner::run_alter_owner(&p, engine, txn),
        PhysicalPlan::CreateTrigger(p) => trigger::run_create_trigger(&p, engine, txn),
        PhysicalPlan::InsteadOfDml(p) => dml::run_instead_of_dml(&p, engine, txn),
        PhysicalPlan::DropTrigger(p) => trigger::run_drop_trigger(&p, engine, txn),
        PhysicalPlan::AlterTrigger(p) => trigger::run_alter_trigger(&p, engine, txn),
        PhysicalPlan::CreateProcedure(p) => procedure::run_create_procedure(&p, engine, txn),
        PhysicalPlan::DropProcedure(p) => procedure::run_drop_procedure(&p, engine, txn),
        PhysicalPlan::Call(p) => procedure::run_call(&p, engine, txn),
        PhysicalPlan::Do(body) => procedure::run_do(&body, engine, txn),
        PhysicalPlan::CreateFunction(p) => function::run_create_function(&p, engine, txn),
        PhysicalPlan::DropFunction(p) => function::run_drop_function(&p, engine, txn),
        PhysicalPlan::RefreshMaterializedView(name) => {
            run_refresh_materialized_view(&name, engine, txn)
        },
        PhysicalPlan::Grant(p) => dcl::run_grant(&p, engine, txn),
        PhysicalPlan::Revoke(p) => dcl::run_revoke(&p, engine, txn),
        PhysicalPlan::GrantRole(p) => dcl::run_grant_role(&p, engine, txn),
        PhysicalPlan::RevokeRole(p) => dcl::run_revoke_role(&p, engine, txn),
        PhysicalPlan::CreateRole(p) => dcl::run_create_role(&p, engine, txn),
        PhysicalPlan::DropRole(p) => dcl::run_drop_role(&p, engine, txn),
        PhysicalPlan::AlterRole(p) => dcl::run_alter_role(&p, engine, txn),
        PhysicalPlan::RenameRole(p) => dcl::run_rename_role(&p, engine, txn),
        PhysicalPlan::SetRole(p) => dcl::run_set_role(&p, engine, txn),
        PhysicalPlan::CreatePolicy(p) => run_create_policy(&p, engine, txn),
        PhysicalPlan::DropPolicy(p) => run_drop_policy(&p, engine, txn),
        PhysicalPlan::RenamePolicy(p) => run_rename_policy(&p, engine, txn),
        PhysicalPlan::AlterTable(p) => run_alter_table(p, engine, txn),
        PhysicalPlan::Insert(p) => {
            claim_write_target(engine, txn, p.table.id)?;
            run_insert(&p, engine, txn)
        },
        PhysicalPlan::Select(op, est_scan_rows) => run_select(&op, est_scan_rows, engine, txn),
        PhysicalPlan::Update(p) => {
            claim_write_target(engine, txn, p.table.id)?;
            run_update(&p, engine, txn)
        },
        PhysicalPlan::Delete(p) => {
            claim_write_target(engine, txn, p.table.id)?;
            run_delete(&p, engine, txn)
        },
        PhysicalPlan::TruncateCascade(p) => run_truncate(&p, engine, txn),
        PhysicalPlan::Merge(p) => {
            claim_write_target(engine, txn, p.table.id)?;
            dml::run_merge(&p, engine, txn)
        },
        PhysicalPlan::Explain(inner, options) => run_explain(&inner, options, engine, txn),
        PhysicalPlan::Vacuum(options) => run_vacuum(options, engine, txn),
        // REINDEX is a no-op: NusaDB's B-tree indexes are always consistent (MVCC + purge).
        PhysicalPlan::Reindex(target) => char_canon::run_reindex(&target, engine, txn),
        // CLUSTER is a no-op: NusaDB has no user-visible physical row order to reorganize.
        PhysicalPlan::Cluster => Ok(ExecutionResult::Clustered),
        // CHECKPOINT is normally intercepted before a data transaction is opened (it needs a
        // quiesced engine). Reaching it here means it ran inside `txn`, so the engine refuses with
        // its active-transaction error — the honest answer; the interception paths avoid it.
        PhysicalPlan::Checkpoint => engine
            .checkpoint()
            .map(|()| ExecutionResult::CheckpointDone)
            .map_err(Into::into),
        PhysicalPlan::LockTable { tables, mode } => run_lock_table(&tables, mode, engine, txn),
        PhysicalPlan::ShowTables => run_show_tables(engine, txn),
        PhysicalPlan::ShowColumns(schema) => run_show_columns(
            &info_columns::with_view_column_types(schema, engine, txn),
            engine,
            txn,
        ),
        PhysicalPlan::Analyze(p) => run_analyze(p, engine, txn),
        PhysicalPlan::AnalyzeAll => analyze_every_user_table(engine, txn)
            .map(|tables| ExecutionResult::AnalyzedAll { tables }),
        PhysicalPlan::CreateSchema(p) => run_create_schema(&p, engine, txn),
        PhysicalPlan::DropSchema(p) => run_drop_schema(&p, engine, txn),
        PhysicalPlan::CreateDatabase(_) => Ok(ExecutionResult::DatabaseCreated),
        PhysicalPlan::AlterDatabase(_) => Ok(ExecutionResult::DatabaseAltered),
        PhysicalPlan::DropDatabase(p) => run_drop_database(&p, engine, txn),
        // CREATE EXTENSION is accepted for compatibility but installs nothing (no extension system).
        PhysicalPlan::CreateExtension { .. } => Ok(ExecutionResult::ExtensionCreated),
        PhysicalPlan::CreateSequence(p) => run_create_sequence(&p, engine, txn),
        PhysicalPlan::AlterSequence(p) => run_alter_sequence(&p, engine, txn),
        PhysicalPlan::DropSequence(p) => {
            if ddl::sequence_named(engine, txn, &p.name, p.schema.as_deref())?.is_some() {
                ownership::require(engine, txn, ast::ObjectKind::Sequence, &p.name, "drop")?;
            }
            run_drop_sequence(&p, engine, txn)
        },
        PhysicalPlan::CreateIndex(p) => run_create_index(&p, engine, txn),
        PhysicalPlan::DropIndex(p) => run_drop_index(&p, engine, txn),
        PhysicalPlan::SetOperation(p) => run_set_operation(&p, engine, txn),
        PhysicalPlan::Comment(p) => comment::run_comment(&p, engine, txn),
        PhysicalPlan::AlterViewSecurity(p) => run_alter_view_security(&p, engine, txn),
        PhysicalPlan::SetConstraints(s) => deferred::set_constraints(&s, engine, txn),
        PhysicalPlan::BeginTransaction(_)
        | PhysicalPlan::Commit { .. }
        | PhysicalPlan::Rollback { .. }
        | PhysicalPlan::PrepareTransaction(_)
        | PhysicalPlan::CommitPrepared(_)
        | PhysicalPlan::RollbackPrepared(_)
        | PhysicalPlan::SetTransaction(_)
        | PhysicalPlan::SetSessionCharacteristics(_)
        | PhysicalPlan::Savepoint(_)
        | PhysicalPlan::RollbackToSavepoint(_)
        | PhysicalPlan::ReleaseSavepoint(_)
        | PhysicalPlan::SetVariable { .. }
        | PhysicalPlan::ShowVariable(_) => {
            // No connected client reaches this: both wire paths intercept every one of these,
            // verified over a real connection (BEGIN/COMMIT/ROLLBACK, SAVEPOINT/RELEASE/ROLLBACK
            // TO, SET, SHOW). Nor does an `execute` caller — that entry point delegates to
            // `Session::execute`, which handles them.
            //
            // What does reach it is `execute_in_txn` (and its `_as` variants), whose own guard
            // covers only the four transaction-control plans: a savepoint or a SET/SHOW plan
            // passed there lands here. That is the embedding holding a Rust API wrong rather than
            // anything a SQL statement did, so the message names the API that serves these
            // instead of implying the engine broke.
            Err(Error::Internal(
                "this plan needs a session: run it through `Session::execute`, which holds the \
                 transaction, savepoint and variable state it depends on"
                    .to_owned(),
            ))
        },
        // Statement-level PREPARE / EXECUTE / DEALLOCATE need somewhere to keep the statement
        // between calls. Both the embedded `Session` and each wire connection hold a `PreparedStore`
        // and serve these before dispatch (`is_prepare_plan`), so a normal caller never lands here.
        // What does is a raw `execute_in_txn` (no session, no store) — the Rust API held wrong rather
        // than a SQL statement failing, so the message names the entry points that carry a store.
        PhysicalPlan::Prepare { .. }
        | PhysicalPlan::Execute { .. }
        | PhysicalPlan::Deallocate(_) => Err(Error::Unsupported(
            "PREPARE / EXECUTE / DEALLOCATE need a per-connection statement store: run them through \
             `Session::execute` or a wire connection, each of which holds one"
                .to_owned(),
        )),
        // Cursors are per-session state, served from a `CursorStore` before dispatch (`is_cursor_plan`)
        // by both the embedded `Session` and each wire connection. Reaching the stateless dispatch
        // path means neither store was present (a raw `execute_in_txn`), which cannot hold them.
        PhysicalPlan::DeclareCursor { .. }
        | PhysicalPlan::FetchCursor { .. }
        | PhysicalPlan::CloseCursor(_) => Err(Error::Unsupported(
            "DECLARE CURSOR / FETCH / CLOSE need a per-connection cursor store: run them through \
             `Session::execute` or a wire connection, each of which holds one"
                .to_owned(),
        )),
    }
}

/// `LOCK TABLE name [, ...] [IN <mode> MODE]`: acquire a table-level lock on each resolved
/// table, held until the end of the transaction. In auto-commit the lock is released at the implicit
/// commit, so it only protects across statements inside an explicit `BEGIN ... COMMIT`.
///
/// # Errors
/// Propagates lock-acquisition errors (including a deadlock or a lock-manager rejection).
fn run_lock_table(
    tables: &[TableSchema],
    mode: ast::LockMode,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let mode = match mode {
        ast::LockMode::AccessShare => nusadb_core::engine::TableLockMode::AccessShare,
        ast::LockMode::AccessExclusive => nusadb_core::engine::TableLockMode::AccessExclusive,
    };
    for table in tables {
        engine.lock_table(txn, table.id, mode)?;
    }
    Ok(ExecutionResult::TableLocked)
}

/// `VACUUM [FULL] [ANALYZE]`: reclaim dead row versions across all tables, then, for `FULL`, ask
/// the next checkpoints to write the database's files afresh so the space of dead pages returns
/// to the file system, and for `ANALYZE` recompute statistics for every user table. Returns the
/// number of reclaimed versions.
///
/// # Errors
/// Propagates reclaim, table-listing, schema-lookup, and per-table `ANALYZE` errors.
fn run_vacuum(
    options: ast::VacuumOptions,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let reclaimed = engine.vacuum()?;
    if options.full {
        engine.request_full_rewrite()?;
    }
    if options.analyze {
        analyze_every_user_table(engine, txn)?;
    }
    Ok(ExecutionResult::Vacuumed(reclaimed))
}

/// Recompute statistics for every user table under `txn`'s snapshot, returning how many were
/// analyzed. Shared by bare `ANALYZE` and the `ANALYZE` clause of `VACUUM ANALYZE` — the same
/// all-tables maintenance operation. Internal/system tables (the reserved prefix) are not
/// user-analyzable and are skipped. Enumerating under this txn's snapshot includes a table an
/// earlier statement on the same connection committed.
///
/// # Errors
/// Propagates table-listing, schema-lookup, and per-table `ANALYZE` errors.
fn analyze_every_user_table(engine: &dyn StorageEngine, txn: TxnId) -> Result<usize, Error> {
    let mut analyzed = 0;
    for name in engine.list_tables_as_of(txn)? {
        if name.starts_with(crate::SYSTEM_TABLE_PREFIX) {
            continue;
        }
        if let Some(table) = engine.lookup_table_as_of(txn, &name)? {
            // Another session's temporary tables are its own to analyze.
            if temp_schemas::is_other_sessions_pinned(engine, &table.schema) {
                continue;
            }
            let columns: Vec<usize> = (0..table.columns.len()).collect();
            run_analyze(AnalyzePlan { table, columns }, engine, txn)?;
            analyzed += 1;
        }
    }
    Ok(analyzed)
}

fn run_explain(
    plan: &PhysicalPlan,
    options: ast::ExplainOptions,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // Build a single-table cost context when the plan scans exactly one table
    // that has been analyzed; EXPLAIN then annotates each operator with its
    // estimated row count. Multi-table plans and un-analyzed tables format
    // without estimates (no `table_stats` → `ctx` stays `None`).
    let scan_table = single_scan_table(plan);
    let fetched = match scan_table {
        Some(table) => engine.table_stats(table.id)?,
        None => None,
    };
    let ctx = match (scan_table, &fetched) {
        (Some(schema), Some(stats)) => Some(cost::ScanStats::new(schema, stats)),
        _ => None,
    };

    // ANALYZE: actually run a *read-only* statement and report its real row count and total
    // wall time, alongside the estimated plan. A data-modifying statement is rejected rather than
    // executed (its side effects would commit before the EXPLAIN result is even returned).
    // A SELECT runs instrumented: every operator records the rows it actually produced,
    // keyed by its node's address in this same plan tree — so the run executes *this* tree (not a
    // clone) through the row-at-a-time path, whose surfaces carry the per-node counters (the
    // vectorized batch path does not).
    let (execution, actuals) = if options.analyze {
        if plan_modifies_data(plan) {
            return Err(Error::Unsupported(
                "EXPLAIN ANALYZE on a data-modifying statement is not supported; \
                 only read-only statements (SELECT / set operations) can be analyzed"
                    .to_owned(),
            ));
        }
        let _clock = clock::enter_statement(txn);
        let started = std::time::Instant::now();
        let (actual_rows, actuals) = if let PhysicalPlan::Select(op, _est) = plan {
            let session = instrument::Session::begin();
            let rows = ops::execute_op(op, engine, txn)?;
            (rows.len(), Some(session.take()))
        } else {
            let actual_rows = match dispatch(plan.clone(), engine, txn)? {
                ExecutionResult::Rows { rows, .. } => rows.len(),
                _ => 0,
            };
            (actual_rows, None)
        };
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        (Some((actual_rows, elapsed_ms)), actuals)
    } else {
        (None, None)
    };
    let plan_lines = format_plan(plan, 0, ctx.as_ref(), actuals.as_ref(), engine, txn);

    // VERBOSE: the plan's output column names for a row-producing statement.
    let output_columns = if options.verbose {
        describe_columns(plan)
    } else {
        Vec::new()
    };

    let rows = match options.format {
        ast::ExplainFormat::Text => {
            let mut lines = plan_lines;
            if !output_columns.is_empty() {
                lines.push(format!("Output: {}", output_columns.join(", ")));
            }
            if let Some((actual_rows, elapsed_ms)) = execution {
                lines.push(format!(
                    "Execution: actual rows={actual_rows}, total time={elapsed_ms:.3} ms"
                ));
            }
            lines
                .into_iter()
                .map(|line| vec![ast::Value::Text(line)])
                .collect()
        },
        // Structured JSON: one row holding a pretty-printed document.
        ast::ExplainFormat::Json => {
            let mut obj = serde_json::Map::new();
            obj.insert("plan".to_owned(), plan_tree_json(&plan_lines));
            if !output_columns.is_empty() {
                obj.insert(
                    "output".to_owned(),
                    serde_json::Value::Array(
                        output_columns
                            .into_iter()
                            .map(serde_json::Value::String)
                            .collect(),
                    ),
                );
            }
            if let Some((actual_rows, elapsed_ms)) = execution {
                obj.insert(
                    "execution".to_owned(),
                    serde_json::json!({ "actual_rows": actual_rows, "total_time_ms": elapsed_ms }),
                );
            }
            let doc = serde_json::Value::Object(obj);
            let text = plan_json_text(&doc);
            drop_json_flat(doc);
            vec![vec![ast::Value::Text(text)]]
        },
    };
    Ok(ExecutionResult::Rows {
        columns: vec!["plan".to_owned()],
        rows,
        command: RowsCommand::Select,
    })
}

/// How many nesting levels of an `EXPLAIN (FORMAT JSON)` document are indented: deeper levels are
/// written at this level's indentation, so the document grows with the number of plan nodes, not
/// with the square of the plan's depth. A plan node takes two levels (its object and its children
/// array), so every plan up to 32 nodes deep is indented in full.
const PLAN_JSON_INDENT_LEVELS: usize = 64;

/// Drop `doc` a level at a time: a plan document nests as deep as the plan, deeper than dropping
/// it in one recursion would have stack for.
fn drop_json_flat(doc: serde_json::Value) {
    let mut pending = vec![doc];
    while let Some(value) = pending.pop() {
        match value {
            serde_json::Value::Array(items) => pending.extend(items),
            serde_json::Value::Object(fields) => pending.extend(fields.into_iter().map(|(_, v)| v)),
            _ => {},
        }
    }
}

/// `doc` as pretty-printed JSON, two spaces per nesting level up to [`PLAN_JSON_INDENT_LEVELS`].
fn plan_json_text(doc: &serde_json::Value) -> String {
    fn indent(out: &mut String, level: usize) {
        for _ in 0..level.min(PLAN_JSON_INDENT_LEVELS) {
            out.push_str("  ");
        }
    }
    fn write(out: &mut String, value: &serde_json::Value, level: usize) {
        crate::stack::grow_if_short(|| match value {
            serde_json::Value::Array(items) if !items.is_empty() => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    out.push_str(if i == 0 { "\n" } else { ",\n" });
                    indent(out, level + 1);
                    write(out, item, level + 1);
                }
                out.push('\n');
                indent(out, level);
                out.push(']');
            },
            serde_json::Value::Object(fields) if !fields.is_empty() => {
                out.push('{');
                for (i, (key, field)) in fields.iter().enumerate() {
                    out.push_str(if i == 0 { "\n" } else { ",\n" });
                    indent(out, level + 1);
                    out.push_str(&serde_json::Value::String(key.clone()).to_string());
                    out.push_str(": ");
                    write(out, field, level + 1);
                }
                out.push('\n');
                indent(out, level);
                out.push('}');
            },
            // A scalar, or an empty array or object, is written as compact JSON writes it.
            other => out.push_str(&other.to_string()),
        });
    }
    let mut out = String::new();
    write(&mut out, doc, 0);
    out
}

/// Build the `EXPLAIN (FORMAT JSON)` plan tree from the rendered text lines.
///
/// The text formatter emits exactly one self-line per operator at its tree depth, with children at
/// `depth + 1`, so the indentation faithfully encodes the tree: leading two-space groups give the
/// depth and the trimmed remainder is the node label. Reusing the rendered lines keeps the JSON in
/// lock-step with the text plan (no second formatter to drift). Each node becomes
/// `{ "node": <label>, "children": [ … ] }`; an empty plan yields `null`.
fn plan_tree_json(lines: &[String]) -> serde_json::Value {
    struct Node {
        label: String,
        children: Vec<usize>,
    }

    // The object is put together from the values built below it: `json!` would serialize the
    // children again, a walk over the whole subtree at every level.
    fn build(arena: &[Node], i: usize) -> serde_json::Value {
        crate::stack::grow_if_short(|| {
            let Some(node) = arena.get(i) else {
                return serde_json::Value::Null;
            };
            let children = node.children.iter().map(|&c| build(arena, c)).collect();
            let mut object = serde_json::Map::new();
            object.insert(
                "node".to_owned(),
                serde_json::Value::String(node.label.clone()),
            );
            object.insert("children".to_owned(), serde_json::Value::Array(children));
            serde_json::Value::Object(object)
        })
    }

    let mut arena: Vec<Node> = Vec::with_capacity(lines.len());
    // `stack[d]` is the index of the current ancestor at depth `d`.
    let mut stack: Vec<usize> = Vec::new();
    for line in lines {
        let depth = line.bytes().take_while(|b| *b == b' ').count() / 2;
        let idx = arena.len();
        arena.push(Node {
            label: line.trim_start().to_owned(),
            children: Vec::new(),
        });
        stack.truncate(depth);
        if let Some(&parent) = stack.last()
            && let Some(node) = arena.get_mut(parent)
        {
            node.children.push(idx);
        }
        stack.push(idx);
    }

    if arena.is_empty() {
        serde_json::Value::Null
    } else {
        build(&arena, 0)
    }
}

/// The scanned-row count at or above which a supported single-table SELECT is routed to the
/// vectorized batch path by default (selective routing). The batch
/// path's columnar materialization only pays off at scale — measured a ~13–15% win at 100k rows and
/// parity at ~10k — so smaller scans stay on the
/// row path, where they are at least as fast. The metric is the *scanned* row count (the rows the
/// batch operators process), not the post-filter output, because that is what the per-batch overhead
/// is amortized over.
const VECTORIZED_MIN_ROWS: u64 = 50_000;

/// Whether a plan-time scanned-row estimate is large enough to route to the vectorized batch path.
/// Chooses only the *execution strategy* — the rows produced are identical either way, and
/// [`vectorized::execute`](crate::vectorized::execute) still falls back to the row path for any plan
/// shape it does not support.
pub(super) const fn meets_vectorize_threshold(est_scan_rows: u64) -> bool {
    est_scan_rows >= VECTORIZED_MIN_ROWS
}

/// The lone table a plan scans, or `None` when it scans zero or more than one
/// (joins) — the single-table case the cost context can resolve ordinals for.
fn single_scan_table(plan: &PhysicalPlan) -> Option<&TableSchema> {
    match plan {
        PhysicalPlan::Select(op, _) => {
            let mut found = None;
            let mut count = 0usize;
            collect_scan_tables(op, &mut found, &mut count);
            if count == 1 { found } else { None }
        },
        PhysicalPlan::Explain(inner, _) => single_scan_table(inner),
        _ => None,
    }
}

fn collect_scan_tables<'a>(
    op: &'a PhysicalOperator,
    found: &mut Option<&'a TableSchema>,
    count: &mut usize,
) {
    crate::stack::grow_if_short(|| collect_scan_tables_step(op, found, count));
}

/// [`collect_scan_tables`], with the stack to go on with.
fn collect_scan_tables_step<'a>(
    op: &'a PhysicalOperator,
    found: &mut Option<&'a TableSchema>,
    count: &mut usize,
) {
    match op {
        PhysicalOperator::SeqScan { table, .. }
        | PhysicalOperator::IndexScan { table, .. }
        | PhysicalOperator::IndexPoints { table, .. }
        | PhysicalOperator::VectorKnn { table, .. } => {
            *count += 1;
            if found.is_none() {
                *found = Some(table);
            }
        },
        PhysicalOperator::OneRow
        | PhysicalOperator::InfoSchemaScan { .. }
        | PhysicalOperator::Values { .. }
        | PhysicalOperator::SetOperation(_) => {},
        PhysicalOperator::Filter { input, .. }
        | PhysicalOperator::Sort { input, .. }
        | PhysicalOperator::Project { input, .. }
        | PhysicalOperator::ProjectSet { input, .. }
        | PhysicalOperator::Limit { input, .. }
        | PhysicalOperator::Distinct { input }
        | PhysicalOperator::DistinctOn { input, .. }
        | PhysicalOperator::ScalarAggregate { input, .. }
        | PhysicalOperator::GroupAggregate { input, .. }
        | PhysicalOperator::GroupingSetsAggregate { input, .. }
        | PhysicalOperator::Window { input, .. }
        | PhysicalOperator::LockRows { input, .. }
        | PhysicalOperator::Sample { input, .. } => {
            collect_scan_tables(input, found, count);
        },
        PhysicalOperator::NestedLoopJoin { left, right, .. }
        | PhysicalOperator::HashJoin { left, right, .. }
        | PhysicalOperator::LateralJoin { left, right, .. } => {
            collect_scan_tables(left, found, count);
            collect_scan_tables(right, found, count);
        },
        PhysicalOperator::WithRecursive { ctes, body } => {
            // Walk the body and every CTE term. A recursive term always scans its synthetic table,
            // so a recursive query reports more than one scan and never takes the single-table
            // cost path — which is correct: a synthetic CTE table has no `table_stats`.
            collect_scan_tables(body, found, count);
            for cte in ctes {
                collect_scan_tables(&cte.base, found, count);
                collect_scan_tables(&cte.recursive, found, count);
            }
        },
        // A data-modifying CTE's statement runs separately; only the body contributes outer scans.
        PhysicalOperator::WithModifying { body, .. } => collect_scan_tables(body, found, count),
    }
}

/// The EXPLAIN text lines of `plan`, `depth` levels in.
fn format_plan(
    plan: &PhysicalPlan,
    depth: usize,
    ctx: Option<&cost::ScanStats>,
    actuals: Option<&HashMap<usize, u64>>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Vec<String> {
    crate::stack::grow_if_short(|| format_plan_step(plan, depth, ctx, actuals, engine, txn))
}

/// [`format_plan`], with the stack to go on with.
#[allow(
    clippy::too_many_lines,
    reason = "one exhaustive match arm per physical plan type, inherently long; splitting it \
              would scatter the EXPLAIN formatting across many tiny helpers with no clarity gain"
)]
fn format_plan_step(
    plan: &PhysicalPlan,
    depth: usize,
    ctx: Option<&cost::ScanStats>,
    actuals: Option<&HashMap<usize, u64>>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Vec<String> {
    let indent = "  ".repeat(depth);
    match plan {
        PhysicalPlan::Batch(children) => children
            .iter()
            .flat_map(|c| format_plan(c, depth, ctx, actuals, engine, txn))
            .collect(),
        PhysicalPlan::CreateTable(p) => vec![format!("{indent}CreateTable: {}", p.table)],
        PhysicalPlan::CreateTableAs(p) => {
            let mut lines = vec![format!("{indent}CreateTableAs: {}", p.name)];
            lines.extend(format_op(&p.body, depth + 1, ctx, actuals, engine, txn));
            lines
        },
        PhysicalPlan::DropTable(p) => vec![format!("{indent}DropTable: {}", p.table)],
        PhysicalPlan::CreateMaterializedView(p) => {
            let mut lines = vec![format!("{indent}CreateMaterializedView: {}", p.name)];
            lines.extend(format_op(&p.body, depth + 1, ctx, actuals, engine, txn));
            lines
        },
        PhysicalPlan::CreateView(p) => vec![format!("{indent}CreateView: {}", p.name)],
        PhysicalPlan::DropView(p) => vec![format!("{indent}DropView: {}", p.name)],
        PhysicalPlan::CreateEnum(p) => vec![format!("{indent}CreateEnum: {}", p.name)],
        PhysicalPlan::DropType(p) => vec![format!("{indent}DropType: {}", p.name)],
        PhysicalPlan::CreateComposite(p) => vec![format!("{indent}CreateComposite: {}", p.name)],
        PhysicalPlan::CreateDomain(p) => vec![format!("{indent}CreateDomain: {}", p.name)],
        PhysicalPlan::DropDomain(p) => vec![format!("{indent}DropDomain: {}", p.name)],
        PhysicalPlan::AlterOwner(p) => vec![format!(
            "{indent}AlterOwner: {} {}",
            p.kind.keyword(),
            p.name
        )],
        PhysicalPlan::CreateTrigger(p) => {
            vec![format!("{indent}CreateTrigger: {} ON {}", p.name, p.table)]
        },
        PhysicalPlan::InsteadOfDml(p) => {
            vec![format!(
                "{indent}InsteadOfDml: {} ON VIEW {}",
                p.event.as_str(),
                p.view.name
            )]
        },
        PhysicalPlan::AlterTrigger(p) => {
            vec![format!(
                "{indent}AlterTrigger: {} ON {} RENAME TO {}",
                p.name, p.table, p.new_name
            )]
        },
        PhysicalPlan::DropTrigger(p) => {
            vec![format!("{indent}DropTrigger: {} ON {}", p.name, p.table)]
        },
        PhysicalPlan::CreateProcedure(p) => {
            vec![format!("{indent}CreateProcedure: {}", p.name)]
        },
        PhysicalPlan::DropProcedure(p) => vec![format!(
            "{indent}DropProcedure: {}",
            routine_names(&p.routines)
        )],
        PhysicalPlan::Call(p) => vec![format!("{indent}Call: {}", p.name)],
        PhysicalPlan::Do(_) => vec![format!("{indent}Do")],
        PhysicalPlan::CreateFunction(p) => vec![format!("{indent}CreateFunction: {}", p.name)],
        PhysicalPlan::DropFunction(p) => vec![format!(
            "{indent}DropFunction: {}",
            routine_names(&p.routines)
        )],
        PhysicalPlan::RefreshMaterializedView(name) => {
            vec![format!("{indent}RefreshMaterializedView: {name}")]
        },
        PhysicalPlan::CreatePolicy(p) => {
            vec![format!("{indent}CreatePolicy: {} ON {}", p.name, p.table)]
        },
        PhysicalPlan::DropPolicy(p) => {
            vec![format!("{indent}DropPolicy: {} ON {}", p.name, p.table)]
        },
        PhysicalPlan::RenamePolicy(p) => vec![format!(
            "{indent}RenamePolicy: {} ON {} RENAME TO {}",
            p.name, p.table, p.new_name
        )],
        // Access-control statements have no operator tree; the plan line names the statement and
        // how many grantees or roles it touches, which is all EXPLAIN can usefully say.
        PhysicalPlan::Grant(p) => {
            vec![format!("{indent}Grant: {} grantee(s)", p.grantees.len())]
        },
        PhysicalPlan::Revoke(p) => {
            vec![format!("{indent}Revoke: {} grantee(s)", p.grantees.len())]
        },
        PhysicalPlan::GrantRole(p) => vec![format!(
            "{indent}GrantRole: {} role(s) to {} member(s)",
            p.roles.len(),
            p.members.len()
        )],
        PhysicalPlan::RevokeRole(p) => vec![format!(
            "{indent}RevokeRole: {} role(s) from {} member(s)",
            p.roles.len(),
            p.members.len()
        )],
        PhysicalPlan::CreateRole(p) => vec![format!("{indent}CreateRole: {}", p.name)],
        PhysicalPlan::DropRole(p) => {
            vec![format!("{indent}DropRole: {}", p.names.join(", "))]
        },
        PhysicalPlan::AlterRole(p) => vec![format!("{indent}AlterRole: {}", p.name)],
        PhysicalPlan::RenameRole(p) => vec![format!(
            "{indent}RenameRole: {} RENAME TO {}",
            p.name, p.new_name
        )],
        PhysicalPlan::SetRole(p) => vec![format!(
            "{indent}SetRole: {}",
            p.role.as_deref().unwrap_or("NONE")
        )],
        PhysicalPlan::AlterTable(p) => vec![format!("{indent}AlterTable{}", format_alter(p))],
        PhysicalPlan::Insert(p) => {
            let source = match &p.source {
                InsertSource::Values(rows) => format!("{} row(s)", rows.len()),
                InsertSource::Select(_) => "select".to_owned(),
            };
            vec![format!("{indent}Insert into {} ({source})", p.table.name)]
        },
        PhysicalPlan::Update(p) => {
            let mut lines = vec![format!(
                "{indent}Update {} ({} assignment(s){})",
                p.table.name,
                p.assignments.len(),
                if p.filter.is_some() { ", filtered" } else { "" },
            )];
            if p.from.is_none() {
                lines.extend(target_rows_lines(
                    &p.table,
                    p.filter.as_ref(),
                    depth + 1,
                    engine,
                    txn,
                ));
            }
            lines
        },
        PhysicalPlan::Merge(p) => vec![format!(
            "{indent}Merge into {} using {} ({} when-clause(s))",
            p.table.name,
            p.source.name,
            p.whens.len(),
        )],
        PhysicalPlan::Delete(p) => {
            let mut lines = vec![format!(
                "{indent}Delete from {}{}",
                p.table.name,
                if p.filter.is_some() {
                    " (filtered)"
                } else {
                    ""
                },
            )];
            if p.using.is_none() {
                lines.extend(target_rows_lines(
                    &p.table,
                    p.filter.as_ref(),
                    depth + 1,
                    engine,
                    txn,
                ));
            }
            lines
        },
        PhysicalPlan::TruncateCascade(p) => {
            let cascade = if p.cascade { " cascade" } else { "" };
            vec![format!("{indent}Truncate{cascade} from {}", p.table)]
        },
        PhysicalPlan::Select(op, _) => format_op(op, depth, ctx, actuals, engine, txn),
        PhysicalPlan::Explain(inner, _) => {
            let mut lines = vec![format!("{indent}Explain")];
            lines.extend(format_plan(inner, depth + 1, ctx, actuals, engine, txn));
            lines
        },
        PhysicalPlan::BeginTransaction(_) => vec![format!("{indent}BeginTransaction")],
        PhysicalPlan::Commit { .. } => vec![format!("{indent}Commit")],
        PhysicalPlan::PrepareTransaction(gid) => vec![format!("{indent}PrepareTransaction: {gid}")],
        PhysicalPlan::CommitPrepared(gid) => vec![format!("{indent}CommitPrepared: {gid}")],
        PhysicalPlan::RollbackPrepared(gid) => vec![format!("{indent}RollbackPrepared: {gid}")],
        PhysicalPlan::Rollback { .. } => vec![format!("{indent}Rollback")],
        PhysicalPlan::SetTransaction(_) => vec![format!("{indent}SetTransaction")],
        PhysicalPlan::SetSessionCharacteristics(_) => {
            vec![format!("{indent}SetSessionCharacteristics")]
        },
        PhysicalPlan::Savepoint(name) => vec![format!("{indent}Savepoint {name}")],
        PhysicalPlan::RollbackToSavepoint(name) => {
            vec![format!("{indent}RollbackToSavepoint {name}")]
        },
        PhysicalPlan::ReleaseSavepoint(name) => vec![format!("{indent}ReleaseSavepoint {name}")],
        PhysicalPlan::SetConstraints(_) => vec![format!("{indent}SetConstraints")],
        PhysicalPlan::SetVariable { name, .. } => vec![format!("{indent}SetVariable {name}")],
        PhysicalPlan::ShowVariable(name) => vec![format!("{indent}ShowVariable {name}")],
        PhysicalPlan::ShowTables => vec![format!("{indent}ShowTables")],
        PhysicalPlan::ShowColumns(schema) => {
            vec![format!("{indent}ShowColumns {}", schema.name)]
        },
        PhysicalPlan::Vacuum(options) => vec![format!(
            "{indent}Vacuum{}{}",
            if options.full { " FULL" } else { "" },
            if options.analyze { " ANALYZE" } else { "" }
        )],
        PhysicalPlan::Reindex(_) => vec![format!("{indent}Reindex")],
        PhysicalPlan::Cluster => vec![format!("{indent}Cluster (no-op)")],
        PhysicalPlan::Checkpoint => vec![format!("{indent}Checkpoint")],
        PhysicalPlan::Analyze(p) => vec![format!(
            "{indent}Analyze: {} ({} column(s))",
            p.table.name,
            p.columns.len(),
        )],
        PhysicalPlan::AnalyzeAll => vec![format!("{indent}Analyze (all user tables)")],
        PhysicalPlan::LockTable { tables, mode } => {
            let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
            let mode = match mode {
                crate::ast::LockMode::AccessShare => "ACCESS SHARE",
                crate::ast::LockMode::AccessExclusive => "ACCESS EXCLUSIVE",
            };
            vec![format!(
                "{indent}LockTable {} IN {mode} MODE",
                names.join(", ")
            )]
        },
        PhysicalPlan::Prepare { name, .. } => vec![format!("{indent}Prepare: {name}")],
        PhysicalPlan::Execute { name, args } => {
            vec![format!("{indent}Execute: {name} ({} arg(s))", args.len())]
        },
        PhysicalPlan::Deallocate(target) => match target {
            crate::ast::DeallocateTarget::All => vec![format!("{indent}Deallocate: ALL")],
            crate::ast::DeallocateTarget::Name(name) => {
                vec![format!("{indent}Deallocate: {name}")]
            },
        },
        PhysicalPlan::DeclareCursor { name, query, .. } => {
            let mut out = vec![format!("{indent}DeclareCursor: {name}")];
            out.extend(format_plan(query, depth + 1, ctx, actuals, engine, txn));
            out
        },
        PhysicalPlan::FetchCursor { name, .. } => vec![format!("{indent}Fetch: {name}")],
        PhysicalPlan::CloseCursor(target) => match target {
            crate::ast::CloseTarget::All => vec![format!("{indent}Close: ALL")],
            crate::ast::CloseTarget::Name(name) => vec![format!("{indent}Close: {name}")],
        },
        PhysicalPlan::Comment(p) => vec![format!("{indent}Comment: {}", p.target.describe())],
        PhysicalPlan::AlterViewSecurity(p) => {
            vec![format!("{indent}Alter View: {}", p.written)]
        },
        PhysicalPlan::CreateSchema(p) => vec![format!("{indent}CreateSchema: {}", p.name)],
        PhysicalPlan::DropSchema(p) => vec![format!("{indent}DropSchema: {}", p.name)],
        PhysicalPlan::CreateDatabase(p) => vec![format!("{indent}CreateDatabase: {}", p.name)],
        PhysicalPlan::AlterDatabase(p) => vec![format!("{indent}AlterDatabase: {}", p.name)],
        PhysicalPlan::DropDatabase(p) => {
            let how = if p.force { "force" } else { "backup-then-drop" };
            vec![format!("{indent}DropDatabase: {} ({how})", p.name)]
        },
        PhysicalPlan::CreateExtension { name } => {
            vec![format!("{indent}CreateExtension (no-op): {name}")]
        },
        PhysicalPlan::CreateSequence(p) => {
            vec![format!("{indent}CreateSequence: {}", p.def.name)]
        },
        PhysicalPlan::AlterSequence(p) => vec![format!("{indent}AlterSequence: {}", p.name)],
        PhysicalPlan::DropSequence(p) => vec![format!("{indent}DropSequence: {}", p.name)],
        PhysicalPlan::CreateIndex(p) => vec![format!(
            "{indent}CreateIndex: {} on {}",
            p.def.name, p.def.table.0
        )],
        PhysicalPlan::DropIndex(p) => vec![format!("{indent}DropIndex: {}", p.name)],
        PhysicalPlan::SetOperation(p) => {
            let mut lines = vec![format!("{indent}SetOperation")];
            format_set_tree(&p.tree, depth + 1, &mut lines, actuals, engine, txn);
            lines
        },
    }
}

/// Format a set-operation tree for `EXPLAIN`.
fn format_set_tree(
    tree: &SetOpTree<PhysicalOperator>,
    depth: usize,
    lines: &mut Vec<String>,
    actuals: Option<&HashMap<usize, u64>>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) {
    crate::stack::grow_if_short(|| format_set_tree_step(tree, depth, lines, actuals, engine, txn));
}

/// [`format_set_tree`], with the stack to go on with.
fn format_set_tree_step(
    tree: &SetOpTree<PhysicalOperator>,
    depth: usize,
    lines: &mut Vec<String>,
    actuals: Option<&HashMap<usize, u64>>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) {
    let indent = "  ".repeat(depth);
    match tree {
        SetOpTree::Leaf(op) => lines.extend(format_op(op, depth, None, actuals, engine, txn)),
        SetOpTree::Node {
            op,
            all,
            left,
            right,
        } => {
            let all = if *all { " ALL" } else { "" };
            lines.push(format!("{indent}{op:?}{all}"));
            format_set_tree(left, depth + 1, lines, actuals, engine, txn);
            format_set_tree(right, depth + 1, lines, actuals, engine, txn);
        },
    }
}

/// The EXPLAIN text lines of the subqueries `exprs` hold, `depth` levels in: the plan of each, under
/// a line that says whether it runs once or again for each row it is evaluated on. A subquery that
/// reads an outer row is planned again for each outer row, with that row's values as index keys;
/// it is shown as planned for a sample outer row.
fn subplan_lines<'a>(
    exprs: impl IntoIterator<Item = &'a TypedExpr>,
    depth: usize,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Vec<String> {
    let indent = "  ".repeat(depth);
    let mut lines = Vec::new();
    for plan in exprs.into_iter().flat_map(TypedExpr::subquery_plans) {
        let mut plan = plan.clone();
        let correlated = ops::plan_has_outer_column(&plan);
        if correlated {
            if let Some(filter) = plan.filter.as_mut() {
                ops::sample_outer_bounds(filter);
            }
            lines.push(format!("{indent}SubPlan (for each outer row)"));
        } else {
            lines.push(format!("{indent}SubPlan (once)"));
        }
        let op = crate::planner::plan_select(plan);
        lines.extend(format_op(&op, depth + 1, None, None, engine, txn));
    }
    lines
}

/// The EXPLAIN lines under a plain `UPDATE` or `DELETE` of `table`: how its target rows are found,
/// then the plans of the subqueries of its `WHERE`.
fn target_rows_lines(
    table: &TableSchema,
    filter: Option<&TypedExpr>,
    depth: usize,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Vec<String> {
    let indent = "  ".repeat(depth);
    let access = dml::describe_target_rows(table, filter, engine, txn)
        .unwrap_or_else(|_| format!("SeqScan: {}", table.name));
    let mut lines = vec![format!("{indent}{access}")];
    lines.extend(subplan_lines(filter, depth, engine, txn));
    lines
}

/// The EXPLAIN lines of the right input of a hash join whose rows are looked up in `index` by the
/// left input's keys: the filter over the scan, if any, then the index lookup.
fn keyed_right_lines(right: &PhysicalOperator, index: &str, depth: usize) -> Vec<String> {
    let (scan, filtered) = match right {
        PhysicalOperator::Filter { input, .. } => (input.as_ref(), true),
        other => (other, false),
    };
    let PhysicalOperator::SeqScan { table, .. } = scan else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let mut depth = depth;
    if filtered {
        lines.push(format!("{}Filter", "  ".repeat(depth)));
        depth += 1;
    }
    lines.push(format!(
        "{}IndexScan: {} using {index} (keys from the other side)",
        "  ".repeat(depth),
        table.name
    ));
    lines
}

/// The EXPLAIN text lines of `op` and the operators under it, `depth` levels in.
fn format_op(
    op: &PhysicalOperator,
    depth: usize,
    ctx: Option<&cost::ScanStats>,
    actuals: Option<&HashMap<usize, u64>>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Vec<String> {
    crate::stack::grow_if_short(|| format_op_step(op, depth, ctx, actuals, engine, txn))
}

/// [`format_op`], with the stack to go on with.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-operator EXPLAIN formatter; length tracks the operator set"
)]
fn format_op_step(
    op: &PhysicalOperator,
    depth: usize,
    ctx: Option<&cost::ScanStats>,
    actuals: Option<&HashMap<usize, u64>>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Vec<String> {
    let indent = "  ".repeat(depth);
    let mut lines = Vec::new();
    match op {
        PhysicalOperator::SeqScan { table, columns } => {
            // Show the projection-pushdown narrowing when present.
            if columns.is_empty() {
                lines.push(format!("{indent}SeqScan: {}", table.name));
            } else {
                lines.push(format!(
                    "{indent}SeqScan: {} (project {}/{} cols)",
                    table.name,
                    columns.len(),
                    table.columns.len()
                ));
            }
        },
        PhysicalOperator::VectorKnn {
            table,
            column_ordinal,
            k,
            metric,
            ..
        } => {
            // Say whether an HNSW index actually serves this search or it falls back to an exact
            // scan — the executor uses the declared index only if one was built for THIS metric, so
            // without this the plan for an index-backed search and a brute-force scan read the same,
            // and a user cannot verify the feature most worth verifying in the product.
            let index = list_vector_indexes(engine, txn).ok().and_then(|indexes| {
                indexes.into_iter().find(|v| {
                    (&v.schema, &v.table) == (&table.schema, &table.name)
                        && v.column_ordinal == *column_ordinal
                        && v.metric == *metric
                })
            });
            match index {
                Some(v) => lines.push(format!(
                    "{indent}VectorKnn: {} using HNSW index {} (k={k}, metric={})",
                    table.name,
                    v.name,
                    metric.operator_class()
                )),
                None => lines.push(format!(
                    "{indent}VectorKnn: {} exact scan, no HNSW index for {} (k={k})",
                    table.name,
                    metric.operator_class()
                )),
            }
        },
        PhysicalOperator::IndexScan { table, index, .. } => {
            lines.push(format!("{indent}IndexScan: {} using {index}", table.name));
        },
        PhysicalOperator::IndexPoints {
            table,
            index,
            points,
            ..
        } => {
            lines.push(format!(
                "{indent}IndexScan: {} using {index} ({} keys)",
                table.name,
                points.len()
            ));
        },
        PhysicalOperator::OneRow => lines.push(format!("{indent}OneRow")),
        PhysicalOperator::Values { rows } => {
            lines.push(format!("{indent}Values ({} rows)", rows.len()));
        },
        PhysicalOperator::SetOperation(set_op) => {
            lines.push(format!("{indent}SetOperation"));
            format_set_tree(&set_op.tree, depth + 1, &mut lines, actuals, engine, txn);
        },
        PhysicalOperator::InfoSchemaScan { view, .. } => {
            lines.push(format!("{indent}InfoSchemaScan: {}", view.view_name()));
        },
        PhysicalOperator::Filter { input, predicate } => {
            lines.push(format!("{indent}Filter"));
            lines.extend(subplan_lines([predicate], depth + 1, engine, txn));
            // The index a bound computed when the statement runs (`now()`) reads through, as the
            // scan below will: computed now, with this statement's clock.
            let narrowed = stable_bounds::narrowed_input(input, predicate, engine, txn)
                .ok()
                .flatten();
            let input = narrowed.as_ref().map_or(&**input, |n| &n.scan);
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::Sample { input, percent, .. } => {
            lines.push(format!("{indent}Sample ({percent}%)"));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::LockRows {
            input, table, mode, ..
        } => {
            let strength = match mode {
                nusadb_core::engine::RowLockMode::Exclusive => "FOR UPDATE",
                nusadb_core::engine::RowLockMode::Shared => "FOR SHARE",
            };
            lines.push(format!("{indent}LockRows ({strength} on {})", table.name));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::Sort {
            input,
            keys,
            limit_ties,
            top_n,
        } => {
            let suffix = if limit_ties.is_some() {
                " with ties".to_owned()
            } else if let Some(m) = top_n {
                // Limit-aware top-N: a bounded selection, not a full sort.
                format!(" top-{m}")
            } else {
                String::new()
            };
            lines.push(format!("{indent}Sort ({} key(s)){suffix}", keys.len()));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::Project { input, columns } => {
            lines.push(format!("{indent}Project ({} column(s))", columns.len()));
            lines.extend(subplan_lines(
                columns.iter().map(|c| &c.expr),
                depth + 1,
                engine,
                txn,
            ));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::ProjectSet { input, columns, .. } => {
            lines.push(format!("{indent}ProjectSet ({} column(s))", columns.len()));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::Limit {
            input,
            count,
            offset,
        } => {
            if *offset > 0 {
                lines.push(format!("{indent}Limit {count} offset {offset}"));
            } else {
                lines.push(format!("{indent}Limit {count}"));
            }
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::Distinct { input } => {
            lines.push(format!("{indent}Distinct"));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::DistinctOn { input, keys } => {
            lines.push(format!("{indent}DistinctOn ({} key(s))", keys.len()));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::ScalarAggregate { input, calls } => {
            lines.push(format!(
                "{indent}ScalarAggregate ({} aggregate(s))",
                calls.len()
            ));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::GroupAggregate {
            input,
            group_keys,
            calls,
        } => {
            lines.push(format!(
                "{indent}GroupAggregate ({} key(s), {} aggregate(s))",
                group_keys.len(),
                calls.len()
            ));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::GroupingSetsAggregate {
            input,
            group_keys,
            grouping_sets,
            calls,
        } => {
            lines.push(format!(
                "{indent}GroupingSetsAggregate ({} set(s), {} key(s), {} aggregate(s))",
                grouping_sets.len(),
                group_keys.len(),
                calls.len()
            ));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::Window {
            input,
            windows,
            top_n,
        } => {
            let suffix = top_n.map_or(String::new(), |m| format!(" top-{m}"));
            lines.push(format!(
                "{indent}Window ({} function(s)){suffix}",
                windows.len()
            ));
            lines.extend(format_op(input, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::NestedLoopJoin {
            left, right, kind, ..
        } => {
            let kind_label = match kind {
                ast::JoinKind::Inner => "Inner",
                ast::JoinKind::Left => "Left",
                ast::JoinKind::Right => "Right",
                ast::JoinKind::Full => "Full",
                ast::JoinKind::Cross => "Cross",
            };
            lines.push(format!("{indent}NestedLoopJoin ({kind_label})"));
            lines.extend(format_op(left, depth + 1, ctx, actuals, engine, txn));
            lines.extend(format_op(right, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::HashJoin {
            left,
            right,
            keys,
            kind,
            left_width,
            coalesce_pairs,
            ..
        } => {
            let kind_label = match kind {
                ast::JoinKind::Inner => "Inner",
                ast::JoinKind::Left => "Left",
                ast::JoinKind::Right => "Right",
                ast::JoinKind::Full => "Full",
                ast::JoinKind::Cross => "Cross",
            };
            lines.push(format!(
                "{indent}HashJoin ({kind_label}, {} key(s))",
                keys.len()
            ));
            lines.extend(format_op(left, depth + 1, ctx, actuals, engine, txn));
            // The right rows looked up by the left input's keys, as the join will read them.
            let keyed = keyed_join::keyed_right(
                left,
                right,
                keys,
                *kind,
                coalesce_pairs,
                *left_width,
                engine,
                txn,
            )
            .ok()
            .flatten();
            match keyed {
                Some(keyed) => lines.extend(keyed_right_lines(right, &keyed.index, depth + 1)),
                None => lines.extend(format_op(right, depth + 1, ctx, actuals, engine, txn)),
            }
        },
        PhysicalOperator::LateralJoin {
            left, right, kind, ..
        } => {
            let kind_label = match kind {
                ast::JoinKind::Inner => "Inner",
                ast::JoinKind::Left => "Left",
                ast::JoinKind::Right => "Right",
                ast::JoinKind::Full => "Full",
                ast::JoinKind::Cross => "Cross",
            };
            lines.push(format!("{indent}LateralJoin ({kind_label})"));
            lines.extend(format_op(left, depth + 1, ctx, actuals, engine, txn));
            lines.extend(format_op(right, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::WithRecursive { ctes, body } => {
            lines.push(format!("{indent}WithRecursive ({} CTE(s))", ctes.len()));
            for cte in ctes {
                let label = if cte.union_all { "UNION ALL" } else { "UNION" };
                lines.push(format!("{indent}  RecursiveCte ({label})"));
                lines.extend(format_op(&cte.base, depth + 2, ctx, actuals, engine, txn));
                lines.extend(format_op(
                    &cte.recursive,
                    depth + 2,
                    ctx,
                    actuals,
                    engine,
                    txn,
                ));
            }
            lines.extend(format_op(body, depth + 1, ctx, actuals, engine, txn));
        },
        PhysicalOperator::WithModifying { ctes, body } => {
            // The operator runs data-modifying CTEs and read-only ones computed once alike; the
            // label says which it holds.
            let once = ctes
                .iter()
                .filter(|cte| matches!(cte.plan, PhysicalPlan::Select(..)))
                .count();
            let modifying = ctes.len() - once;
            lines.push(match (modifying, once) {
                (0, _) => format!("{indent}WithMaterialized ({once} CTE(s))"),
                (_, 0) => format!("{indent}WithModifying ({modifying} CTE(s))"),
                _ => format!(
                    "{indent}WithModifying ({modifying} CTE(s), {once} materialized CTE(s))"
                ),
            });
            lines.extend(format_op(body, depth + 1, ctx, actuals, engine, txn));
        },
    }
    // Annotate this operator's own line with its estimated row count and subtree cost when a cost
    // context is available (i.e. the single scanned table has been analyzed).
    if let (Some(ctx), Some(first)) = (ctx, lines.first_mut()) {
        use std::fmt::Write as _;
        let _ = write!(
            first,
            " (est. rows={:.0} cost={:.1})",
            cost::estimate_rows(op, Some(ctx)),
            cost::estimate_cost(op, Some(ctx)),
        );
    }
    // EXPLAIN ANALYZE: annotate with the rows the node actually produced during the
    // instrumented run — next to the estimate above, that is the est-vs-actual comparison. A node
    // with no recorded count never ran (e.g. a branch short-circuited away).
    if let (Some(actuals), Some(first)) = (actuals, lines.first_mut()) {
        use std::fmt::Write as _;
        match actuals.get(&instrument::key(op)) {
            Some(n) => {
                let _ = write!(first, " (actual rows={n})");
            },
            None => first.push_str(" (never executed)"),
        }
    }
    lines
}

/// Engine-scoped system catalog of materialized views' defining SQL, so `REFRESH` can recompute
/// them. A two-text-column table (`name`, `def`) created lazily — no treaty change.
pub(crate) const MATVIEW_CATALOG: &str = "nusadb_matviews";

/// Engine-scoped system catalog of non-materialized views' defining SQL, inlined by the analyzer on
/// read. Same shape as [`MATVIEW_CATALOG`].
pub(super) const VIEW_CATALOG: &str = "nusadb_views";

/// Engine-scoped system catalog of non-materialized views' explicit column-name lists, keyed by view
/// name. Present only for views created with `CREATE VIEW name (cols) AS ...`; `def` is the
/// tab-separated column names. Same `(name, def)` shape as [`VIEW_CATALOG`].
const VIEW_COLUMNS_CATALOG: &str = "nusadb_view_columns";

/// Engine-scoped system catalog of non-materialized views created `WITH CHECK OPTION`, keyed by view
/// name. Presence of a row means the option is on; `def` records the mode text (`cascaded`) for
/// forward-compat. Same `(name, def)` shape as [`VIEW_CATALOG`]. A view without the option has no row
/// here, so older catalogs (predating the option) read as "off" with no migration.
const VIEW_CHECK_CATALOG: &str = "nusadb_view_check_options";

/// Engine-scoped system catalog of the plain views that read their relations with their owner's
/// privileges and row-level security, keyed by view; `def` is `owner`. A view made with
/// `security_invoker = true` has no row, and neither has one made by a release before views ran as
/// their owner, so both read with their reader's rights. Same `(name, def)` shape as
/// [`VIEW_CATALOG`].
pub(super) const VIEW_SECURITY_CATALOG: &str = "nusadb_view_security";

/// The text [`VIEW_SECURITY_CATALOG`] records for a view that runs as its owner.
pub(super) const RUNS_AS_OWNER: &str = "owner";

/// Engine-scoped system catalog of the search path each plain view was made under, keyed by view:
/// `(view key, schemas joined by commas, a NUL, the place of the view's definition row)`, in the
/// shape of [`VIEW_CATALOG`]. A view with no row was made by an earlier release, or over a temporary
/// table, and resolves through its reader's path, as does one whose definition row is no longer the
/// recorded one (the engine never gives a row's place to another).
const VIEW_PATH_CATALOG: &str = "nusadb_view_search_paths";

/// `(name, def)` text schema of the view catalog tables.
const VIEW_CATALOG_SCHEMA: [ColumnType; 2] = [ColumnType::Text, ColumnType::Text];

/// Separator joining a view's explicit column names in [`VIEW_COLUMNS_CATALOG`]'s `def` column.
const VIEW_COLUMN_SEP: char = '\t';

/// Look up the named view-catalog table, creating it (lazily) if it does not exist yet.
fn ensure_view_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
) -> Result<nusadb_core::TableId, Error> {
    if let Some(schema) = engine.lookup_table_as_of(txn, catalog)? {
        return Ok(schema.id);
    }
    let def = TableDef {
        schema: "public".to_owned(),
        name: catalog.to_owned(),
        columns: vec![
            ColumnDef {
                name: "name".to_owned(),
                ty: ColumnType::Text,
                nullable: false,
            },
            ColumnDef {
                name: "def".to_owned(),
                ty: ColumnType::Text,
                nullable: false,
            },
        ],
    };
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// Persist (or replace) a view's defining SQL in `catalog`.
fn store_view_def(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    name: &str,
    def_sql: &str,
) -> Result<(), Error> {
    store_view_def_at(engine, txn, catalog, name, def_sql)?;
    Ok(())
}

/// [`store_view_def`], returning where the row is.
fn store_view_def_at(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    name: &str,
    def_sql: &str,
) -> Result<nusadb_core::engine::Tid, Error> {
    delete_view_def(engine, txn, catalog, name)?;
    insert_view_def(engine, txn, catalog, name, def_sql)
}

/// Add the row `name`, `def_sql` to `catalog` without looking for one of the name, which the
/// caller has removed, and return where it is.
fn insert_view_def(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    name: &str,
    def_sql: &str,
) -> Result<nusadb_core::engine::Tid, Error> {
    let cat = ensure_view_catalog(engine, txn, catalog)?;
    let row = [
        ast::Value::Text(name.to_owned()),
        ast::Value::Text(def_sql.to_owned()),
    ];
    let bytes = row::encode(&row, &VIEW_CATALOG_SCHEMA)?;
    Ok(engine.insert(txn, cat, &bytes)?)
}

/// Fetch a view's defining SQL from `catalog`, or `None` if it has none recorded.
fn load_view_def(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    name: &str,
) -> Result<Option<String>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok(None);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if !crate::rbac::may_name(&bytes, name) {
            continue;
        }
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if let [ast::Value::Text(n), ast::Value::Text(def)] = row.as_slice()
            && n == name
        {
            return Ok(Some(def.clone()));
        }
    }
    Ok(None)
}

/// Where a view's row in `catalog` is, or `None` if it has none.
fn view_def_tid(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    name: &str,
) -> Result<Option<nusadb_core::engine::Tid>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok(None);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if !crate::rbac::may_name(&bytes, name) {
            continue;
        }
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if let [ast::Value::Text(n), _] = row.as_slice()
            && n == name
        {
            return Ok(Some(tid));
        }
    }
    Ok(None)
}

/// Remove a view's row from `catalog`, returning whether one was deleted.
fn delete_view_def(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    name: &str,
) -> Result<bool, Error> {
    let rows = view_def_rows(engine, txn, catalog, name)?;
    delete_catalog_rows(engine, txn, &rows)
}

/// Where every row of `catalog` that holds the view `name` is, in one pass over it: the table and
/// the rows (none when the catalog does not exist).
fn view_def_rows(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    name: &str,
) -> Result<CatalogRows, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok(CatalogRows::default());
    };
    let mut tids = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if !crate::rbac::may_name(&bytes, name) {
            continue;
        }
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if matches!(row.first(), Some(ast::Value::Text(n)) if n == name) {
            tids.push(tid);
        }
    }
    Ok(CatalogRows {
        table: Some(cat.id),
        tids,
    })
}

/// [`view_def_rows`] for every row of `catalog` named one of `names`, each of which holds `part`,
/// in one pass over it.
fn view_def_rows_named(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    part: &str,
    names: &[&str],
) -> Result<CatalogRows, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok(CatalogRows::default());
    };
    let mut tids = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if !crate::rbac::may_name(&bytes, part) {
            continue;
        }
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if matches!(row.first(), Some(ast::Value::Text(n)) if names.contains(&n.as_str())) {
            tids.push(tid);
        }
    }
    Ok(CatalogRows {
        table: Some(cat.id),
        tids,
    })
}

/// Remove the record kept under `key` in `catalog` and the note of the sequences it reads
/// ([`seq_identity::note_key`]), in one pass over the catalog.
///
/// # Errors
/// Storage errors.
fn forget_with_note(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    key: &str,
) -> Result<(), Error> {
    let note = seq_identity::note_key(key);
    let rows = view_def_rows_named(engine, txn, catalog, key, &[key, &note])?;
    delete_catalog_rows(engine, txn, &rows).map(drop)
}

/// Rows of one catalog table ([`view_def_rows`]).
#[derive(Debug, Default)]
struct CatalogRows {
    table: Option<nusadb_core::TableId>,
    tids: Vec<nusadb_core::engine::Tid>,
}

/// Delete `rows`, returning whether there were any.
fn delete_catalog_rows(
    engine: &dyn StorageEngine,
    txn: TxnId,
    rows: &CatalogRows,
) -> Result<bool, Error> {
    let Some(table) = rows.table else {
        return Ok(false);
    };
    for &tid in &rows.tids {
        engine.delete(txn, table, tid)?;
    }
    Ok(!rows.tids.is_empty())
}

/// The **scannable** indexes of table `name` under `txn`'s snapshot, as planner
/// [`IndexInfo`](crate::IndexInfo)s.
///
/// The shared body of every production `Catalog::list_indexes` adapter (the session/EXECUTE
/// catalogs and the wire's).
/// Since the backing-index unification, this includes the `PRIMARY KEY` / `UNIQUE` constraint-backing indexes (maintained
/// on every write like explicit ones), so the fundamental point-get plans an `IndexScan` instead
/// of a full-table `SeqScan`. Only a **complete** index (every live row has an entry —
/// [`StorageEngine::index_is_complete`]) is offered: a stale one, e.g. recovered from a data dir
/// written before backing-index maintenance existed, would silently drop rows if scanned, so it
/// stays catalog-visible but is never a scan candidate. The full `WHERE` filter is always
/// re-applied above the scan, so an offered index only narrows it.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn catalog_list_indexes(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Vec<crate::IndexInfo>, Error> {
    let Some(schema) = engine.lookup_table_as_of(txn, name)? else {
        return Ok(Vec::new());
    };
    scannable_indexes_of(engine, txn, &schema)
}

/// [`catalog_list_indexes`] for the table identified as `(schema, name)`: the key the analyzer
/// holds once a reference is resolved, which never goes back through the search path.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn catalog_list_indexes_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<Vec<crate::IndexInfo>, Error> {
    let Some(table) = engine.lookup_table_as_of_in(txn, schema, name)? else {
        return Ok(Vec::new());
    };
    scannable_indexes_of(engine, txn, &table)
}

/// The indexes of `schema` the planner may scan through. An index another transaction created
/// and has not committed is left out: its entries are visible only to that transaction.
pub(super) fn scannable_indexes_of(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &TableSchema,
) -> Result<Vec<crate::IndexInfo>, Error> {
    let defs = engine.list_indexes_as_of(txn, schema.id)?;
    let mut out = Vec::with_capacity(defs.len());
    for mut def in defs {
        let Some(id) = engine.lookup_table_index(def.table, &def.name)? else {
            continue;
        };
        if !engine.index_is_complete(id)? {
            continue;
        }
        // A partial index holds only the rows satisfying its predicate. It is offered with that
        // predicate, and the planner scans it only for a query whose `WHERE` implies it. An index
        // keyed on expressions is offered too; the planner uses it only for a predicate on the
        // same expression.
        let predicate_len = unique_index::split_predicate(&def).0.map(str::len);
        // An index an earlier release built over a CHAR(n) column may hold a value with trailing
        // blanks its row no longer has. A column index is scanned through every spelling of the
        // key (`scan::legacy_index_entries`); an expression over such a column cannot be spelled,
        // and a predicate over one may have admitted rows by that older value, so such an index is
        // not offered until REINDEX. The same holds for an index whose key or predicate touches
        // json. The recorded legacy set is read first (cached), so the key and predicate are
        // re-read only for an index an earlier release built.
        if (!def.key_exprs.is_empty() || predicate_len.is_some())
            && char_canon::needs_legacy_probe(engine, txn, id, &def, schema)?
        {
            continue;
        }
        // The predicate is what follows the `NULLS NOT DISTINCT` tag, if any: the stored text's end.
        let predicate = predicate_len
            .zip(def.predicate.take())
            .map(|(len, mut text)| {
                text.drain(..text.len().saturating_sub(len));
                text
            });
        out.push(crate::IndexInfo {
            name: def.name,
            columns: def.columns,
            key_exprs: def.key_exprs,
            unique: def.unique,
            predicate,
        });
    }
    Ok(out)
}

/// A partial index's predicate as the planner holds it: its top-level `AND` conjuncts, resolved
/// against the table and constant-folded, shared rather than copied.
pub(crate) type PartialPredicate = std::sync::Arc<[crate::planner::TypedExpr]>;

/// The column ordinals a partial index's predicate reads, sorted.
pub(crate) type PredicateColumns = std::sync::Arc<[usize]>;

/// The partial-index predicates of `table`, resolved for the planner (see
/// [`PartialPredicates::get`]).
///
/// A resolved predicate depends only on its text and on the table's name and columns (the analysis
/// resolves nothing through a catalog), so each thread remembers what it resolved, per table. The
/// table's name and columns are compared once here, not once per index, and a predicate already
/// resolved is handed out as a shared reference: planning a query on a table with many partial
/// indexes neither re-parses nor copies them.
pub(crate) fn partial_index_predicates(table: &TableSchema) -> PartialPredicates<'_> {
    PREDICATE_MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        let current = memo
            .get(&table.id)
            .is_some_and(|m| m.name == table.name && m.columns == table.columns);
        if !current {
            if memo.len() >= MEMO_TABLES && !memo.contains_key(&table.id) {
                memo.clear();
            }
            memo.insert(table.id, TableMemo::of(table));
        }
    });
    PartialPredicates { table }
}

/// How many tables a thread remembers predicates for, and how many predicates per table, before
/// it starts over.
const MEMO_TABLES: usize = 64;
const MEMO_PREDICATES: usize = 256;

/// The predicates resolved against one table (by name and columns, which is all they depend on).
struct TableMemo {
    name: String,
    columns: Vec<ColumnDef>,
    resolved: HashMap<String, Option<(PartialPredicate, PredicateColumns)>>,
}

impl TableMemo {
    fn of(table: &TableSchema) -> Self {
        Self {
            name: table.name.clone(),
            columns: table.columns.clone(),
            resolved: HashMap::new(),
        }
    }

    fn is_for(&self, table: &TableSchema) -> bool {
        self.name == table.name && self.columns == table.columns
    }
}

thread_local! {
    static PREDICATE_MEMO: std::cell::RefCell<HashMap<nusadb_core::TableId, TableMemo>> =
        std::cell::RefCell::new(HashMap::new());
}

/// The partial-index predicates of one table (from [`partial_index_predicates`]).
pub(crate) struct PartialPredicates<'t> {
    table: &'t TableSchema,
}

impl PartialPredicates<'_> {
    /// The predicate `sql` of one of the table's partial indexes, resolved exactly as the write
    /// path resolves it to decide which rows the index holds (`dml::build_index_target`), so the
    /// planner reasons about the same predicate. `None` when it no longer analyzes (the write path
    /// then does not maintain the index) or when its value could depend on the session (a
    /// `TIMESTAMPTZ`/`TIMETZ` value): such an index is never scanned. With it come the columns it
    /// reads: a query whose `WHERE` reads not all of them cannot imply it.
    pub(crate) fn get(&self, sql: &str) -> Option<(PartialPredicate, PredicateColumns)> {
        let table = self.table;
        let hit = PREDICATE_MEMO.with(|memo| {
            memo.borrow()
                .get(&table.id)
                .and_then(|m| m.resolved.get(sql).cloned())
        });
        if let Some(found) = hit {
            return found;
        }
        let resolved = resolve_partial_index_predicate(sql, table).map(|conjuncts| {
            let mut columns = Vec::new();
            for conjunct in &conjuncts {
                crate::planner::collect_columns(conjunct, &mut columns);
            }
            columns.sort_unstable();
            columns.dedup();
            (
                PartialPredicate::from(conjuncts),
                PredicateColumns::from(columns),
            )
        });
        PREDICATE_MEMO.with(|memo| {
            let mut memo = memo.borrow_mut();
            let entry = memo.entry(table.id).or_insert_with(|| TableMemo::of(table));
            if entry.is_for(table) {
                if entry.resolved.len() >= MEMO_PREDICATES {
                    entry.resolved.clear();
                }
                entry.resolved.insert(sql.to_owned(), resolved.clone());
            }
        });
        resolved
    }
}

/// [`PartialPredicates::get`] without the memo.
fn resolve_partial_index_predicate(
    sql: &str,
    table: &TableSchema,
) -> Option<Vec<crate::planner::TypedExpr>> {
    fn flatten(expr: crate::planner::TypedExpr, out: &mut Vec<crate::planner::TypedExpr>) {
        match expr.kind {
            crate::planner::TypedExprKind::Binary {
                left,
                op: ast::BinaryOp::And,
                right,
            } => {
                flatten(*left, out);
                flatten(*right, out);
            },
            kind => out.push(crate::planner::TypedExpr { kind, ty: expr.ty }),
        }
    }
    let typed = crate::analyzer::analyze_check_predicate(sql, table, &dml::EmptyCatalog).ok()?;
    if !crate::analyzer::expr_is_index_immutable(&typed) {
        return None;
    }
    let folded = crate::planner::fold_constants(typed);
    let mut conjuncts = Vec::new();
    flatten(folded, &mut conjuncts);
    // A predicate folded to `true` holds for every row.
    conjuncts.retain(|c| {
        !matches!(
            c.kind,
            crate::planner::TypedExprKind::Literal(ast::Value::Bool(true))
        )
    });
    Some(conjuncts)
}

/// The ANALYZE statistics of table `name` under `txn`'s snapshot, for cost-based planning
/// — the shared body of every production `Catalog::table_stats` adapter.
///
/// `None` (never analyzed) leaves planning heuristic.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn catalog_table_stats(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<nusadb_core::TableStats>, Error> {
    let Some(schema) = engine.lookup_table_as_of(txn, name)? else {
        return Ok(None);
    };
    engine.table_stats(schema.id).map_err(Into::into)
}

/// [`catalog_table_stats`] for the table identified as `(schema, name)`.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn catalog_table_stats_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<Option<nusadb_core::TableStats>, Error> {
    let Some(table) = engine.lookup_table_as_of_in(txn, schema, name)? else {
        return Ok(None);
    };
    engine.table_stats(table.id).map_err(Into::into)
}

/// The `O(1)` approximate live-row count of table `name` under `txn`'s snapshot — the shared body of
/// every production `Catalog::approx_row_count` adapter.
///
/// The vectorized-routing cardinality fallback used when a table has no `ANALYZE` stats. `0` when the
/// table is unknown (the caller then gives no hint).
///
/// # Errors
/// Propagates storage errors.
pub fn catalog_approx_row_count(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<u64, Error> {
    let Some(schema) = engine.lookup_table_as_of(txn, name)? else {
        return Ok(0);
    };
    approx_rows_of(engine, schema.id)
}

/// The approximate row count of the table `table`, for a plan's estimate. A table that a
/// transaction committing meanwhile has dropped has no size any more: it is counted as empty, and
/// the statement then finds it gone when it reads it, instead of failing with an internal error
/// while it is planned.
fn approx_rows_of(engine: &dyn StorageEngine, table: nusadb_core::TableId) -> Result<u64, Error> {
    match engine.approx_row_count(table) {
        Err(nusadb_core::Error::TableNotFound { .. }) => Ok(0),
        other => Ok(other?),
    }
}

/// [`catalog_approx_row_count`] for the table identified as `(schema, name)`.
///
/// # Errors
/// Propagates storage errors.
pub fn catalog_approx_row_count_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<u64, Error> {
    let Some(table) = engine.lookup_table_as_of_in(txn, schema, name)? else {
        return Ok(0);
    };
    approx_rows_of(engine, table.id)
}

/// The schema the view filed under the dotted key `key` was created in, when recorded (see
/// `Catalog::view_filed_in`).
///
/// # Errors
/// Propagates storage errors.
pub fn view_filed_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<Option<String>, Error> {
    object_schema::filed_in(engine, txn, object_schema::VIEW, key)
}

/// The schema the sequence filed under the dotted key `key` was created in, when recorded (see
/// `Catalog::sequence_filed_in`).
///
/// # Errors
/// Propagates storage errors.
pub fn sequence_filed_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<Option<String>, Error> {
    object_schema::filed_in(engine, txn, object_schema::SEQUENCE, key)
}

/// The defining SQL of the non-materialized view `name`, read from the view catalog under `txn`'s
/// snapshot. Used by the analyzer's `Catalog::lookup_view` adapters to inline the view body.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn lookup_view_definition(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<String>, Error> {
    let read = VIEW_DEFINITIONS.with(|held| {
        held.borrow()
            .as_ref()
            .filter(|(of, _)| *of == txn)
            .map(|(_, definitions)| definitions.get(name).cloned())
    });
    if let Some(found) = read {
        return Ok(found.map(|(definition, tid)| {
            LAST_VIEW_ROW.with(|last| *last.borrow_mut() = Some((txn, name.to_owned(), tid)));
            definition
        }));
    }
    let Some(cat) = engine.lookup_table_as_of(txn, VIEW_CATALOG)? else {
        return Ok(None);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if let [ast::Value::Text(n), ast::Value::Text(def)] = row.as_slice()
            && n == name
        {
            // Where the row is, for the search-path lookup that follows reading a view.
            LAST_VIEW_ROW.with(|last| *last.borrow_mut() = Some((txn, n.clone(), tid)));
            return Ok(Some(def.clone()));
        }
    }
    Ok(None)
}

/// The definition of every view of a transaction with the place of its row, keyed by name: the
/// first row of each name in catalog order, the one a scan for the name finds.
type ViewDefinitions = HashMap<String, (String, nusadb_core::engine::Tid)>;

thread_local! {
    /// The view definitions [`with_view_definitions`] read for a transaction, which
    /// [`lookup_view_definition`] answers from for that transaction instead of scanning the view
    /// catalog.
    static VIEW_DEFINITIONS: std::cell::RefCell<Option<(TxnId, ViewDefinitions)>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with the view catalog `txn` sees read once, so that every view `f` reads in `txn` on
/// this thread is found without another scan of it. `f` must not change the view catalog in `txn`.
///
/// # Errors
/// Propagates storage/decode errors, and `f`'s.
pub(super) fn with_view_definitions<R>(
    engine: &dyn StorageEngine,
    txn: TxnId,
    f: impl FnOnce() -> Result<R, Error>,
) -> Result<R, Error> {
    /// Puts back what the thread held before, however `f` ends.
    struct Restore(Option<(TxnId, ViewDefinitions)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let before = self.0.take();
            VIEW_DEFINITIONS.with(|held| *held.borrow_mut() = before);
        }
    }
    let mut definitions = ViewDefinitions::new();
    if let Some(cat) = engine.lookup_table_as_of(txn, VIEW_CATALOG)? {
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
            if let [ast::Value::Text(n), ast::Value::Text(def)] = row.as_slice() {
                definitions
                    .entry(n.clone())
                    .or_insert_with(|| (def.clone(), tid));
            }
        }
    }
    let _restore = Restore(VIEW_DEFINITIONS.with(|held| held.replace(Some((txn, definitions)))));
    f()
}

thread_local! {
    /// The transaction, key and place of the view definition row [`lookup_view_definition`] read
    /// last on this thread, so [`lookup_view_bindings`] does not scan the view catalog again for
    /// the view just read.
    static LAST_VIEW_ROW: std::cell::RefCell<Option<(TxnId, String, nusadb_core::engine::Tid)>> =
        const { std::cell::RefCell::new(None) };
}

/// Forget where the view definition row read last is, once a rename has moved it: a view of the
/// same name read again in the transaction is found at its new place.
fn forget_last_view_row() {
    LAST_VIEW_ROW.with(|last| *last.borrow_mut() = None);
}

/// The explicit output column names of the non-materialized view `name`, or empty if none.
///
/// Declared via `CREATE VIEW name (cols) AS ...`. Used by the analyzer's
/// `Catalog::lookup_view_columns` adapters to rename the inlined view body positionally.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn lookup_view_columns(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Vec<String>, Error> {
    Ok(
        load_view_def(engine, txn, VIEW_COLUMNS_CATALOG, name)?.map_or_else(Vec::new, |joined| {
            joined.split(VIEW_COLUMN_SEP).map(str::to_owned).collect()
        }),
    )
}

/// Whether the non-materialized view `name` was created `WITH CHECK OPTION` — a row in the
/// check-option catalog means it was.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn lookup_view_check_option(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<bool, Error> {
    Ok(load_view_def(engine, txn, VIEW_CHECK_CATALOG, name)?.is_some())
}

/// Production adapter: the role plain view `key` reads its relations as.
///
/// That is its owner for a view that runs with its owner's rights and `None` for one that runs
/// with its reader's (see [`Catalog::view_definer`](crate::Catalog::view_definer)).
///
/// # Errors
/// Propagates catalog storage errors.
pub fn lookup_view_definer(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<Option<String>, Error> {
    if load_view_def(engine, txn, VIEW_SECURITY_CATALOG, key)?.is_none() {
        return Ok(None);
    }
    // A view whose owner key is not its own reads as the bootstrap superuser's, as it does for
    // every other question of ownership (see `ownership::relation_owner_key`).
    let owner = match ownership::relation_owner_key(engine, txn, key, Relation::View)? {
        Some(object) => crate::rbac::object_owner(engine, txn, ast::ObjectKind::Table, &object)?,
        None => crate::BOOTSTRAP_SUPERUSER.to_owned(),
    };
    Ok(Some(owner))
}

/// Production adapter: what the unqualified names of plain view `key` were bound to.
///
/// `None` for a view made without a record (see
/// [`Catalog::lookup_view_bindings`](crate::Catalog::lookup_view_bindings)).
///
/// # Errors
/// Propagates catalog storage errors.
pub fn lookup_view_bindings(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    definition: &str,
) -> Result<Option<crate::analyzer::NameBindings>, Error> {
    // The record names the row of the view's definition it was made with: a view an earlier
    // release made again since (dropping and making it, or replacing it) has another row, since
    // the engine never gives a row's place to another, and is read as that release reads it.
    let _ = definition;
    let (Some(record), note) = seq_identity::load_with_record(engine, txn, VIEW_PATH_CATALOG, key)?
    else {
        return Ok(None);
    };
    let Some((made_at, bindings)) = split_binding_record(&record) else {
        return Ok(None);
    };
    let remembered = LAST_VIEW_ROW.with(|last| {
        last.borrow()
            .as_ref()
            .and_then(|(t, name, tid)| (*t == txn && name == key).then_some(*tid))
    });
    let at = match remembered {
        Some(tid) => Some(tid),
        None => view_def_tid(engine, txn, VIEW_CATALOG, key)?,
    };
    if at.map(tid_text).as_deref() != Some(made_at) {
        return Ok(None);
    }
    // The sequences it names, by identity, when it has a note written for the same row.
    let noted = note.and_then(|text| seq_identity::read(&text, at));
    Ok(Some(match noted {
        Some(noted) => bindings.with_identities(noted.identities),
        None => bindings,
    }))
}

/// [`lookup_view_bindings`] for every plain view at once, by view key, in one pass over the view
/// catalog and one over the binding catalog: the views with no record of their own are absent.
pub(super) fn view_bindings(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<std::collections::HashMap<String, crate::analyzer::NameBindings>, Error> {
    view_bindings_of(engine, txn, None)
}

/// Whether the stored bytes of a catalog row may hold a text that, lowercased, holds `lower`, the
/// lowercased name a look for what reads an object searches the definitions for. Only ASCII is
/// folded here: a row with any other byte, or a name that is not ASCII, may hold it.
fn may_spell(bytes: &[u8], lower: &str) -> bool {
    let needle = lower.as_bytes();
    !lower.is_ascii()
        || !bytes.is_ascii()
        || needle.is_empty()
        || bytes
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

/// The records of some plain views, by view key ([`lookup_view_bindings`]).
pub(super) type ViewRecords = std::collections::HashMap<String, crate::analyzer::NameBindings>;

/// The plain views a look for what reads the object `name` (`lower`, lowercased) has to judge, as
/// key and definition, with the records of those among them that have one: each view whose
/// definition may spell the name, and each whose note holds it, which is how a note keeps the
/// sequences it notes. The row of any other view is not decoded.
///
/// # Errors
/// Storage errors, and a row of the view catalog that cannot be decoded.
pub(super) fn views_naming(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    lower: &str,
) -> Result<(Vec<(String, String)>, ViewRecords), Error> {
    let Some(views) = engine.lookup_table_as_of(txn, VIEW_CATALOG)? else {
        return Ok((Vec::new(), std::collections::HashMap::new()));
    };
    let mut noted = std::collections::HashSet::new();
    if let Some(records) = engine.lookup_table_as_of(txn, VIEW_PATH_CATALOG)? {
        let mut scan = engine.scan(txn, records.id)?;
        while let Some((_, bytes)) = scan.try_next()? {
            if !crate::rbac::may_name(&bytes, name) {
                continue;
            }
            if let [ast::Value::Text(key), _] =
                row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?.as_slice()
                && let Some(view) = seq_identity::noted_key(key)
            {
                noted.insert(view.to_owned());
            }
        }
    }
    let may_be_noted = |bytes: &[u8]| {
        !noted.is_empty()
            && (noted.len() > FEW_VIEWS
                || noted.iter().any(|key| crate::rbac::may_name(bytes, key)))
    };
    let mut out = Vec::new();
    let mut wanted = std::collections::HashSet::new();
    let mut scan = engine.scan(txn, views.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let spelled = may_spell(&bytes, lower);
        if !spelled && !may_be_noted(&bytes) {
            continue;
        }
        let decoded = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        let [ast::Value::Text(key), ast::Value::Text(def)] = decoded.as_slice() else {
            return Err(Error::Coded {
                message: format!(
                    "system catalog {VIEW_CATALOG} holds a row this build cannot decode; the \
                     statement is refused rather than judged against a partial catalog"
                ),
                sqlstate: crate::error::INTERNAL_ERROR,
            });
        };
        if spelled || noted.contains(key) {
            wanted.insert(key.clone());
            out.push((key.clone(), def.clone()));
        }
    }
    drop(scan);
    let bindings = if wanted.is_empty() {
        std::collections::HashMap::new()
    } else {
        view_bindings_of(engine, txn, Some(&wanted))?
    };
    Ok((out, bindings))
}

/// How many views a lookup of some of them names before every row is decoded instead of only the
/// rows that may hold one of their names.
const FEW_VIEWS: usize = 64;

/// [`view_bindings`], for the views of `only` when it is given: the rows that cannot hold the name
/// of one of them are not decoded while they are few.
fn view_bindings_of(
    engine: &dyn StorageEngine,
    txn: TxnId,
    only: Option<&std::collections::HashSet<String>>,
) -> Result<std::collections::HashMap<String, crate::analyzer::NameBindings>, Error> {
    let mut out = std::collections::HashMap::new();
    let (Some(views), Some(records)) = (
        engine.lookup_table_as_of(txn, VIEW_CATALOG)?,
        engine.lookup_table_as_of(txn, VIEW_PATH_CATALOG)?,
    ) else {
        return Ok(out);
    };
    let may_hold = |bytes: &[u8]| {
        only.is_none_or(|only| {
            only.len() > FEW_VIEWS || only.iter().any(|key| crate::rbac::may_name(bytes, key))
        })
    };
    let wanted = |key: &str| only.is_none_or(|only| only.contains(key));
    // Where each view's definition row is.
    let mut rows = std::collections::HashMap::new();
    let mut scan = engine.scan(txn, views.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if !may_hold(&bytes) {
            continue;
        }
        if let [ast::Value::Text(name), _] = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?.as_slice()
            && wanted(name)
        {
            rows.insert(name.clone(), tid_text(tid));
        }
    }
    drop(scan);
    let mut notes = std::collections::HashMap::new();
    let mut scan = engine.scan(txn, records.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if !may_hold(&bytes) {
            continue;
        }
        if let [ast::Value::Text(name), ast::Value::Text(record)] =
            row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?.as_slice()
        {
            if let Some(view) = seq_identity::noted_key(name) {
                if wanted(view) {
                    notes.insert(view.to_owned(), record.clone());
                }
            } else if wanted(name)
                && let Some((made_at, bindings)) = split_binding_record(record)
                && rows.get(name).is_some_and(|at| at == made_at)
            {
                out.insert(name.clone(), bindings);
            }
        }
    }
    // The sequences each one names, by identity, from a note written for the same row.
    for (view, bindings) in &mut out {
        if let Some(noted) = notes
            .get(view)
            .and_then(|text| seq_identity::read_at(text, rows.get(view).map(String::as_str)))
        {
            *bindings = std::mem::take(bindings).with_identities(noted.identities);
        }
    }
    Ok(out)
}

/// The catalog of what the unqualified names of each row-level security policy were bound to:
/// `(schema, table and policy name joined by tabs; the USING and WITH CHECK texts it was made
/// with, then the bindings, joined by NULs)`, in the shape of [`VIEW_CATALOG`]. A policy whose
/// texts are no longer the recorded ones (an earlier release replaced it) has no record.
const POLICY_BINDINGS_CATALOG: &str = "nusadb_policy_bindings";

/// The key of `policy` of `table` in `schema` in [`POLICY_BINDINGS_CATALOG`].
fn policy_binding_key(schema: &str, table: &str, policy: &str) -> String {
    format!("{schema}\t{table}\t{policy}")
}

/// The catalog of the row-level security policies found reading an object that no longer existed
/// as the database opened (see [`freeze_dangling_policies`]): each row holds the policy's key in
/// [`POLICY_BINDINGS_CATALOG`] and its `USING` and `WITH CHECK` texts then, joined by a NUL, in the
/// shape of [`VIEW_CATALOG`]. While a policy's texts are the recorded ones, each of them reads as
/// `false`, so the policy grants no row and lets no row through, whatever is made later under the
/// names it read. Replacing either text, or dropping the policy, lets it go.
const DANGLING_POLICIES_CATALOG: &str = "nusadb_dangling_policies";

/// The `USING` and `WITH CHECK` texts of a policy as [`DANGLING_POLICIES_CATALOG`] keeps them.
fn policy_texts(using: Option<&str>, check: Option<&str>) -> String {
    format!(
        "{}\u{0}{}",
        using.unwrap_or_default(),
        check.unwrap_or_default()
    )
}

/// Move what the catalogs keep under the policy key `old` to `new`: the names its texts were bound
/// to, and whether it was found reading a dropped object.
fn move_policy_records(
    engine: &dyn StorageEngine,
    txn: TxnId,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let (record, note) =
        seq_identity::load_with_record_at(engine, txn, POLICY_BINDINGS_CATALOG, old)?;
    let old_at = record.as_ref().map(|(at, _)| *at);
    let noted = note.and_then(|text| seq_identity::read(&text, old_at));
    seq_identity::forget(engine, txn, POLICY_BINDINGS_CATALOG, old)?;
    seq_identity::forget(engine, txn, POLICY_BINDINGS_CATALOG, new)?;
    delete_view_def(engine, txn, POLICY_BINDINGS_CATALOG, new)?;
    if let Some((_, record)) = record {
        delete_view_def(engine, txn, POLICY_BINDINGS_CATALOG, old)?;
        let at = store_view_def_at(engine, txn, POLICY_BINDINGS_CATALOG, new, &record)?;
        // The sequences it names by identity follow the record to its new row.
        if let Some(noted) = noted {
            seq_identity::store_moved(engine, txn, POLICY_BINDINGS_CATALOG, new, &noted, at)?;
        }
    }
    let record = load_view_def(engine, txn, DANGLING_POLICIES_CATALOG, old)?;
    delete_view_def(engine, txn, DANGLING_POLICIES_CATALOG, new)?;
    if let Some(record) = record {
        delete_view_def(engine, txn, DANGLING_POLICIES_CATALOG, old)?;
        store_view_def(engine, txn, DANGLING_POLICIES_CATALOG, new, &record)?;
    }
    Ok(())
}

/// Keep every row-level security policy that reads a table, view or schema that does not exist
/// reading as `false` from now on, as the catalog `nusadb_dangling_policies` records.
///
/// An earlier release let such an object be dropped under a policy of another table; a later
/// object under the name, made by anyone, would otherwise be what the policy reads. Run as a
/// database opens, before any session; returns each policy it froze, as `policy p on table s.t`,
/// the ones frozen at an earlier open left out.
///
/// # Errors
/// Storage errors; the transaction is rolled back.
pub fn freeze_dangling_policies(engine: &dyn StorageEngine) -> Result<Vec<String>, Error> {
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    let outcome = session_ctx::acting_as(crate::BOOTSTRAP_SUPERUSER, || {
        freeze_dangling_policies_in(engine, txn)
    });
    match outcome {
        Ok(frozen) => {
            deferred::commit(engine, txn)?;
            Ok(frozen)
        },
        Err(e) => {
            let _ = deferred::rollback(engine, txn);
            Err(e)
        },
    }
}

/// The body of [`freeze_dangling_policies`], in `txn`.
fn freeze_dangling_policies_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<String>, Error> {
    let mut frozen = Vec::new();
    let catalog = ExecCatalog::new(engine, txn);
    for (schema, table, policy) in all_policies(engine, txn)? {
        let Some(on) = engine.lookup_table_as_of_in(txn, &schema, &table)? else {
            continue;
        };
        let key = policy_binding_key(&schema, &table, &policy.name);
        let texts = policy_texts(policy.using.as_deref(), policy.check.as_deref());
        if load_view_def(engine, txn, DANGLING_POLICIES_CATALOG, &key)?.as_deref()
            == Some(texts.as_str())
        {
            continue;
        }
        let names = lookup_policy_bindings(engine, txn, &schema, &table, &policy)?;
        let dangles = [policy.using.as_deref(), policy.check.as_deref()]
            .into_iter()
            .flatten()
            .any(|sql| {
                let (outcome, _) = crate::analyzer::stored_calls(
                    crate::analyzer::StoredText::Policy {
                        sql,
                        table: &on,
                        names: names.clone(),
                    },
                    &catalog,
                );
                matches!(
                    outcome,
                    Err(Error::TableNotFound { .. } | Error::SchemaNotFound { .. })
                )
            });
        if dangles {
            store_view_def(engine, txn, DANGLING_POLICIES_CATALOG, &key, &texts)?;
            frozen.push(format!(
                "policy {} on table {}",
                policy.name,
                crate::analyzer::qualified_display(&schema, &table)
            ));
        }
    }
    Ok(frozen)
}

/// The keys and texts of every policy [`DANGLING_POLICIES_CATALOG`] holds.
fn dangling_policies(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<std::collections::HashMap<String, String>, Error> {
    Ok(
        ddl::scan_text_catalog(engine, txn, DANGLING_POLICIES_CATALOG, &[2])?
            .into_iter()
            .filter_map(|row| {
                <[String; 2]>::try_from(row)
                    .ok()
                    .map(<(String, String)>::from)
            })
            .collect(),
    )
}

/// Record what the names of the policy `p` was made as were bound to.
fn store_policy_bindings(
    engine: &dyn StorageEngine,
    txn: TxnId,
    p: &crate::planner::CreatePolicyPlan,
) -> Result<(), Error> {
    if p.bindings.binds_types() {
        object_schema::mark_schema_type_names(engine, txn)?;
    }
    let record = format!(
        "{}\u{0}{}\u{0}{}",
        p.using.as_deref().unwrap_or_default(),
        p.check.as_deref().unwrap_or_default(),
        p.bindings.encode()
    );
    let key = policy_binding_key(&p.schema, &p.table, &p.name);
    let at = store_view_def_at(engine, txn, POLICY_BINDINGS_CATALOG, &key, &record)?;
    seq_identity::store(
        engine,
        txn,
        POLICY_BINDINGS_CATALOG,
        &key,
        &seq_identity::Noted::of(p.bindings.identities().to_vec()),
        at,
    )
}

/// Production adapter: what the unqualified names of `policy` on `table` of `schema` were bound to.
///
/// `None` for a policy made without a record (see
/// [`Catalog::lookup_policy_bindings`](crate::Catalog::lookup_policy_bindings)).
///
/// # Errors
/// Propagates catalog storage errors.
pub fn lookup_policy_bindings(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    policy: &crate::PolicyDef,
) -> Result<Option<crate::analyzer::NameBindings>, Error> {
    let (Some((at, record)), note) = seq_identity::load_with_record_at(
        engine,
        txn,
        POLICY_BINDINGS_CATALOG,
        &policy_binding_key(schema, table, &policy.name),
    )?
    else {
        return Ok(None);
    };
    let noted = note.and_then(|text| seq_identity::read(&text, Some(at)));
    Ok(
        policy_record_bindings(&record, policy).map(|bindings| match noted {
            Some(noted) => bindings.with_identities(noted.identities),
            None => bindings,
        }),
    )
}

/// The records and notes of every row-level security policy, read in one pass over their catalog,
/// for [`lookup_policy_bindings`] to be answered for each policy without reading it again.
#[derive(Debug, Default)]
pub(super) struct PolicyRecords {
    /// Each policy's record, by its key, with the row it is stored in.
    records: std::collections::HashMap<String, (nusadb_core::engine::Tid, String)>,
    /// Each note, by the key of the policy's record.
    notes: std::collections::HashMap<String, String>,
}

impl PolicyRecords {
    /// Read every record and note of the catalog.
    ///
    /// # Errors
    /// Storage errors.
    pub(super) fn load(engine: &dyn StorageEngine, txn: TxnId) -> Result<Self, Error> {
        let mut out = Self::default();
        let Some(cat) = engine.lookup_table_as_of(txn, POLICY_BINDINGS_CATALOG)? else {
            return Ok(out);
        };
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            if let [ast::Value::Text(name), ast::Value::Text(text)] =
                row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?.as_slice()
            {
                match seq_identity::noted_key(name) {
                    Some(key) => {
                        out.notes
                            .entry(key.to_owned())
                            .or_insert_with(|| text.clone());
                    },
                    None => {
                        out.records
                            .entry(name.clone())
                            .or_insert_with(|| (tid, text.clone()));
                    },
                }
            }
        }
        Ok(out)
    }

    /// What [`lookup_policy_bindings`] gives for `policy` of `table` in `schema`.
    pub(super) fn bindings(
        &self,
        schema: &str,
        table: &str,
        policy: &crate::PolicyDef,
    ) -> Option<crate::analyzer::NameBindings> {
        let key = policy_binding_key(schema, table, &policy.name);
        let (at, record) = self.records.get(&key)?;
        let noted = self
            .notes
            .get(&key)
            .and_then(|text| seq_identity::read(text, Some(*at)));
        policy_record_bindings(record, policy).map(|bindings| match noted {
            Some(noted) => bindings.with_identities(noted.identities),
            None => bindings,
        })
    }
}

/// The bindings the record `record` of `policy` holds, if it was made for its texts.
fn policy_record_bindings(
    record: &str,
    policy: &crate::PolicyDef,
) -> Option<crate::analyzer::NameBindings> {
    let mut parts = record.splitn(3, '\u{0}');
    let (Some(using), Some(check), Some(encoded)) = (parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if using != policy.using.as_deref().unwrap_or_default()
        || check != policy.check.as_deref().unwrap_or_default()
    {
        return None;
    }
    crate::analyzer::NameBindings::decode(encoded)
}

/// Production adapter: whether `schema` holds a sequence named `name` (see
/// [`Catalog::sequence_in`](crate::Catalog::sequence_in)).
///
/// # Errors
/// `40001` when a definition made now finds no such sequence while a drop of it has not
/// committed; propagates catalog storage errors.
pub fn sequence_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<bool, Error> {
    let key = crate::analyzer::qualified_display(schema, name);
    let found = engine.lookup_sequence(&key)?.is_some()
        && filed_key_is(engine, txn, object_schema::SEQUENCE, &key, schema)?;
    if !found
        && crate::analyzer::noting_sequences_now()
        && !schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
    {
        // A definition made now that finds no such sequence holds the name until it is kept: a
        // drop of the sequence that has not committed holds it exclusively, and if that drop rolls
        // back, the definition would be left reading it without noting it. Of the two, the one
        // that comes second fails with `40001`.
        lock_sequence(
            engine,
            txn,
            schema,
            name,
            nusadb_core::engine::RowLockMode::Shared,
        )?;
    }
    Ok(found)
}

/// Production adapter: what tells the sequence `name` of `schema` apart from every other (see
/// [`Catalog::sequence_id`](crate::Catalog::sequence_id)).
///
/// # Errors
/// Propagates catalog storage errors.
pub fn sequence_id(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<Option<crate::analyzer::SequenceMark>, Error> {
    let key = crate::analyzer::qualified_display(schema, name);
    let Some(id) = engine.lookup_sequence(&key)? else {
        return Ok(None);
    };
    if !filed_key_is(engine, txn, object_schema::SEQUENCE, &key, schema)? {
        return Ok(None);
    }
    Ok(Some(crate::analyzer::SequenceMark {
        id: id.0,
        made: seq_identity::made_by(engine, txn, &key, id.0)?,
    }))
}

/// A row's place as the view search-path catalog records it.
fn tid_text(tid: nusadb_core::engine::Tid) -> String {
    format!("{}.{}", tid.page.0, tid.slot.0)
}

/// Production adapter: whether any table inherits from another (the cheap plan-cache gate). Used by
/// the wire server's catalog to answer [`Catalog::any_inheritance`](crate::Catalog::any_inheritance).
pub fn inheritance_any(engine: &dyn StorageEngine, txn: TxnId) -> Result<bool, Error> {
    inheritance::has_any(engine, txn)
}

/// Production adapter: the transitive inheritance descendants of `table`.
///
/// # Errors
/// Propagates storage errors.
pub fn inheritance_descendants(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &str,
) -> Result<Vec<String>, Error> {
    inheritance::descendants(engine, txn, table)
}

/// The transitive inheritance descendants of `table` that a statement of a session reaches.
///
/// `own` is the session's own temporary schema; another session's temporary tables are passed
/// over. Used by the production catalogs for
/// [`Catalog::inheritance_descendants`](crate::Catalog::inheritance_descendants).
///
/// # Errors
/// Propagates storage errors.
pub fn session_inheritance_descendants(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &str,
    own: Option<&str>,
) -> Result<Vec<String>, Error> {
    let below = inheritance::descendants(engine, txn, table)?;
    Ok(temp_schemas::visible_descendants(engine, below, own))
}

/// Production adapter: a stable, order-independent fingerprint of the inheritance + partition
/// catalogs, for [`Catalog::inheritance_fingerprint`](crate::Catalog::inheritance_fingerprint).
///
/// Each row hashes independently (FNV-1a over its stored bytes, seeded per catalog) and the row
/// hashes combine by wrapping addition, so physical row order — which MVCC churn can permute without
/// any logical change — does not affect the value. `0` when neither catalog exists. Cost is a scan of
/// two catalogs whose row counts equal the number of inheritance edges + partitions, so a cached-plan
/// revalidation stays cheap.
pub fn inheritance_partition_fingerprint(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<u64, Error> {
    let mut acc: u64 = 0;
    let mut count: u64 = 0;
    for (seed, name) in [
        (0x9e37_79b9_7f4a_7c15_u64, inheritance::INHERITANCE_CATALOG),
        (0x517c_c1b7_2722_0a95_u64, partition::PARTITION_CATALOG),
    ] {
        let Some(cat) = engine.lookup_table_as_of(txn, name)? else {
            continue;
        };
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((_, bytes)) = scan.try_next()? {
            let mut hash = seed ^ 0xcbf2_9ce4_8422_2325;
            for &b in bytes.iter() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            acc = acc.wrapping_add(hash);
            count += 1;
        }
    }
    Ok(acc ^ count)
}

/// Production adapter: the partition-key columns of `table` if it is a partitioned parent. Used for
/// [`Catalog::partition_key_columns`](crate::Catalog::partition_key_columns).
pub fn partition_key_columns(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &str,
) -> Result<Option<Vec<String>>, Error> {
    partition::parent_key_columns(engine, txn, table)
}

/// Production adapter: the direct partitions of `parent` a query with `constraints` need not scan.
///
/// `constraints` are on the parent's *leading* key column (the analyzer only collects those). Resolves
/// every key column's type from the parent's schema, then tests each partition's bound — for a
/// multi-column key the leading column drives the test. Used for
/// [`Catalog::partitions_to_prune`](crate::Catalog::partitions_to_prune).
pub fn partitions_to_prune(
    engine: &dyn StorageEngine,
    txn: TxnId,
    parent: &str,
    constraints: &[crate::PruneConstraint],
) -> Result<Vec<String>, Error> {
    let Some(key_columns) = partition::parent_key_columns(engine, txn, parent)? else {
        return Ok(Vec::new());
    };
    // `parent` is the schema-qualified metadata key (bare = `public`); split it back into the
    // table's coordinates to resolve the key column types.
    let (parent_schema, parent_name) = crate::analyzer::split_qualified(parent);
    let Some(schema) = engine.lookup_table_as_of_in(
        txn,
        parent_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
        parent_name,
    )?
    else {
        return Ok(Vec::new());
    };
    let key_tys = key_columns
        .iter()
        .map(|kc| schema.columns.iter().find(|c| &c.name == kc).map(|c| c.ty))
        .collect::<Option<Vec<_>>>();
    let Some(key_tys) = key_tys else {
        return Ok(Vec::new());
    };
    partition::prune(engine, txn, parent, &key_tys, constraints)
}

/// Engine-scoped system catalog of `USING hnsw` vector-index declarations. Same `(name, def)`
/// two-text-column shape as the view catalog; `def` is tab-separated `table`, column ordinal,
/// dimension, metric and, for a table outside the default schema, the table's schema. Only the
/// *declaration* is persisted here; the HNSW graph is rebuilt in memory on demand (and persisted
/// separately for a permanent table), so a vector index survives a restart.
const VECTOR_INDEX_CATALOG: &str = "nusadb_vector_indexes";

/// A vector-index declaration read back from [`VECTOR_INDEX_CATALOG`], for the table column
/// the lookup matched on.
pub(super) struct VectorIndexEntry {
    /// The index name — the key under which its persisted graph is stored.
    pub name: String,
    /// The vector dimension `n`.
    pub dim: usize,
}

/// Encode a vector index's `def` column: tab-separated `table`, column ordinal, dimension, the
/// operator-class name of the distance metric, and the table's schema unless it is the default one.
///
/// A def without the schema field means the default schema, which keeps a def written before the
/// field existed, and one an earlier release reads back, meaning what it meant. An earlier release
/// refuses a def with the extra field, so it leaves an index on another schema's table unused
/// rather than taking it for an index on a table of the same name.
fn encode_vector_index_def(
    schema: &str,
    table: &str,
    ordinal: usize,
    dim: usize,
    metric: crate::hnsw::Metric,
) -> String {
    let base = format!("{table}\t{ordinal}\t{dim}\t{}", metric.operator_class());
    if schema == nusadb_core::PUBLIC_SCHEMA {
        base
    } else {
        format!("{base}\t{schema}")
    }
}

/// A vector-index declaration parsed from its `def`: `(schema, table, ordinal, dim, metric)`.
type VectorIndexDef = (String, String, usize, usize, crate::hnsw::Metric);

/// Parse a `def` string written by [`encode_vector_index_def`].
///
/// The metric field was added after the first indexes shipped, so a three-field def (everything
/// written before it existed) reads back as cosine, which is the only metric those indexes were
/// ever built under. That keeps an already-persisted index loadable instead of silently rejected.
/// A def with no schema field is on a table of the default schema.
fn parse_vector_index_def(def: &str) -> Option<VectorIndexDef> {
    let mut parts = def.split('\t');
    let table = parts.next()?.to_owned();
    let ordinal = parts.next()?.parse().ok()?;
    let dim = parts.next()?.parse().ok()?;
    let metric = match parts.next() {
        None => crate::hnsw::Metric::Cosine,
        Some(name) => crate::hnsw::Metric::from_operator_class(name)?,
    };
    let schema = parts
        .next()
        .map_or(nusadb_core::PUBLIC_SCHEMA, |schema| schema)
        .to_owned();
    // Refuse a def with fields beyond the ones understood here. One written by a later build that
    // added something would otherwise be read as if that field did not exist — a downgrade would
    // silently drop whatever it meant. `None` hides the index from queries (they scan exactly, which
    // is right) and it stays droppable by name.
    if parts.next().is_some() {
        return None;
    }
    Some((schema, table, ordinal, dim, metric))
}

/// A vector index enumerated from the catalog: its name and its `(table, column ordinal, dimension)`
/// declaration. Used by `information_schema.statistics` so a `USING hnsw` index is visible to catalog
/// introspection, not just to `EXPLAIN`.
pub(super) struct VectorIndexListing {
    /// The index name.
    pub name: String,
    /// The distance metric the graph is built under.
    pub metric: crate::hnsw::Metric,
    /// The schema of the table the index is on.
    pub schema: String,
    /// The table the index is on.
    pub table: String,
    /// The indexed column's 0-based ordinal in the table.
    pub column_ordinal: usize,
    /// The vector dimension `n`.
    pub dim: usize,
}

/// Every `USING hnsw` vector index declared in the catalog, in catalog order.
pub(super) fn list_vector_indexes(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<VectorIndexListing>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, VECTOR_INDEX_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if let [ast::Value::Text(name), ast::Value::Text(def)] = row.as_slice()
            && let Some((schema, table, column_ordinal, dim, metric)) = parse_vector_index_def(def)
        {
            out.push(VectorIndexListing {
                name: name.clone(),
                schema,
                table,
                column_ordinal,
                dim,
                metric,
            });
        }
    }
    Ok(out)
}

/// Record (or replace) a `USING hnsw` vector index in the catalog.
pub(super) fn store_vector_index(
    engine: &dyn StorageEngine,
    txn: TxnId,
    spec: &crate::planner::VectorIndexSpec,
) -> Result<(), Error> {
    store_view_def(
        engine,
        txn,
        VECTOR_INDEX_CATALOG,
        &spec.name,
        &encode_vector_index_def(
            &spec.schema,
            &spec.table,
            spec.column_ordinal,
            spec.dim,
            spec.metric,
        ),
    )
}

/// Whether a vector index named `name` is already declared (for `IF NOT EXISTS`).
pub(super) fn vector_index_exists(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<bool, Error> {
    Ok(load_view_def(engine, txn, VECTOR_INDEX_CATALOG, name)?.is_some())
}

/// Remove a vector index's declaration and its persisted graph, returning whether a declaration was
/// deleted.
pub(super) fn delete_vector_index(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<bool, Error> {
    // Drop the persisted graph blob too, so a dropped index leaves nothing to reload.
    ops::delete_vector_graph(engine, txn, name)?;
    delete_view_def(engine, txn, VECTOR_INDEX_CATALOG, name)
}

/// Remove every `USING hnsw` vector index declared on the table `table_name` of `schema`, so a
/// `DROP TABLE` does not leave an orphaned vector-index declaration behind (a later same-named table
/// would otherwise inherit a stale index). An index on a table of the same name in another schema is
/// not touched. Names are collected before deleting so the catalog scan is not mutated mid-iteration.
pub(super) fn delete_vector_indexes_for_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table_name: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, VECTOR_INDEX_CATALOG)? else {
        return Ok(());
    };
    let mut names: Vec<String> = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if let [ast::Value::Text(name), ast::Value::Text(def)] = row.as_slice()
            && parse_vector_index_def(def)
                .is_some_and(|(on, table, ..)| on == schema && table == table_name)
        {
            names.push(name.clone());
        }
    }
    drop(scan);
    for name in names {
        delete_vector_index(engine, txn, &name)?;
    }
    Ok(())
}

/// Find an hnsw vector index declared on `table`'s column `ordinal` **and built under `metric`**,
/// if any. Used by the executor to decide whether a k-NN query can use an HNSW search.
///
/// The metric is part of the search, not a property checked afterwards: a column may carry several
/// indexes under different distances, and matching on the column alone would return an arbitrary one
/// of them — leaving every other index permanently unused while still paying to maintain it.
pub(super) fn vector_index_for_column(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &TableSchema,
    ordinal: usize,
    metric: crate::hnsw::Metric,
) -> Result<Option<VectorIndexEntry>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, VECTOR_INDEX_CATALOG)? else {
        return Ok(None);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if let [ast::Value::Text(name), ast::Value::Text(def)] = row.as_slice()
            && let Some((schema, on, column_ordinal, dim, declared)) = parse_vector_index_def(def)
            && schema == table.schema
            && on == table.name
            && column_ordinal == ordinal
            && declared == metric
        {
            // No metric field: the lookup already matched on it, so the caller's own metric is the
            // index's. Carrying a second copy would just be something to drift.
            return Ok(Some(VectorIndexEntry {
                name: name.clone(),
                dim,
            }));
        }
    }
    Ok(None)
}

/// Rewrite every row of a system catalog at its current width and declare the columns it gained.
///
/// Without this the declared shape drifts from what is stored: `row::decode` stops at the declared
/// column count and ignores trailing bytes, so a wide row silently reads narrow. Anything that
/// decodes through the *table's* columns and re-encodes — a dump and restore is the reachable one —
/// would drop the schema column and put back the cross-namespace confusion it was added to end.
///
/// Rows are rewritten before the columns are declared, so an `AddColumn` that is not nullable never
/// meets a row lacking the value. Mirrors what the trigger catalog already did for its own upgrade.
fn upgrade_narrow_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
    cat: nusadb_core::TableId,
    added: &[(&str, bool)],
    decode: impl Fn(&[u8]) -> Result<Vec<ast::Value>, Error>,
) -> Result<(), Error> {
    let mut rewrites = Vec::new();
    let mut scan = engine.scan(txn, cat)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = decode(&bytes)?;
        let widths = vec![ColumnType::Text; row.len()];
        rewrites.push((tid, row::encode(&row, &widths)?));
    }
    drop(scan);
    for (tid, bytes) in rewrites {
        engine.update(txn, cat, tid, &bytes)?;
    }
    for (name, nullable) in added {
        engine.alter_table(
            txn,
            cat,
            &nusadb_core::AlterOp::AddColumn(ColumnDef {
                name: (*name).to_owned(),
                ty: ColumnType::Text,
                nullable: *nullable,
            }),
        )?;
    }
    Ok(())
}

/// Drop every SQL-layer catalog row belonging to `schema` — policies, RLS markers and triggers.
///
/// The engine's own `drop_schema` removes the tables; these three catalogs live above it and were
/// left behind. Two ways that mattered, both of them the same shape as the orphaned policies a
/// table drop already cleans up:
///
/// - A session's temporary schema is torn down on disconnect without going through `DROP TABLE`,
///   so a trigger declared on a temp table outlived the session. Temp schema names are minted from
///   a counter that restarts with the process, so a later session can be handed the same name and
///   inherit the row.
/// - `DROP SCHEMA ... CASCADE` removes the tables and nothing else, so recreating the schema
///   inherits whatever was declared on the old one.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn purge_schema_catalogs(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
) -> Result<(), Error> {
    type DecodeRow = fn(&[u8]) -> Result<Vec<ast::Value>, Error>;
    let catalogs: [(&str, DecodeRow, usize); 2] = [
        (POLICY_CATALOG, decode_policy_row, 7),
        (
            crate::executor::trigger::TRIGGER_CATALOG,
            crate::executor::trigger::decode_catalog_row_for_purge,
            8,
        ),
    ];
    for (catalog, decode, column) in catalogs {
        let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
            continue;
        };
        let mut victims = Vec::new();
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            let row = decode(&bytes)?;
            if matches!(row.get(column), Some(ast::Value::Text(s)) if s == schema) {
                victims.push(tid);
            }
        }
        drop(scan);
        for tid in victims {
            engine.delete(txn, cat.id, tid)?;
        }
    }

    if let Some(cat) = engine.lookup_table_as_of(txn, RLS_CATALOG)? {
        let mut victims = Vec::new();
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            // A legacy marker names no schema and belongs to the default namespace, which is never
            // dropped, so it is left alone here.
            if decode_rls_row(&bytes)?.1.as_deref() == Some(schema) {
                victims.push(tid);
            }
        }
        drop(scan);
        for tid in victims {
            engine.delete(txn, cat.id, tid)?;
        }
    }
    forget_rls_force_in_schema(engine, txn, schema)?;
    // The timing of the constraints of the tables it held.
    deferred::prune_missing_tables(engine, txn)?;
    // The schema's own comment, and those on the tables it held.
    comment::forget_schema(engine, txn, schema)
}

/// Engine-scoped system catalog of tables with row-level security enabled. Two text columns
/// (`table`, `schema`) created lazily; a row's presence means RLS is on for that table.
const RLS_CATALOG: &str = "nusadb_rls";

/// `(table, schema)` text schema of the RLS catalog table.
const RLS_CATALOG_SCHEMA: [ColumnType; 2] = [ColumnType::Text; 2];

/// The pre-`schema` single-column schema, kept for reading rows written before the upgrade.
///
/// Such a row names a table but not the namespace it lives in, and there is no way to recover
/// which one it meant. The two directions are treated differently on purpose:
///
/// - **Reading** it matches any schema, which keeps a table protected that was protected before.
///   Erring the other way would silently switch row-level security off, which is the defect this
///   whole change exists to remove.
/// - **Clearing** it only happens while dropping a table in the default namespace. Otherwise
///   dropping `app.t` would delete the marker guarding `public.t` — the reported exploit, reached
///   through a legacy row instead of a fresh one.
///
/// `ALTER TABLE … {ENABLE|DISABLE} ROW LEVEL SECURITY` refuses on a table such a row covers,
/// because every way of acting would be a guess made silently. It is retired by dropping — or
/// recreating — the table in the default namespace, which is the rule `clear_rls_marker` applies.
/// Dropping some other namespace does not retire it, and should not: the row covers all of them.
/// An earlier version of this comment promised the asymmetry was transitional; nothing implemented
/// that, and saying so was worse than the asymmetry.
const RLS_CATALOG_SCHEMA_LEGACY: [ColumnType; 1] = [ColumnType::Text];

/// One RLS-catalog row as `(table, Option<schema>)`; `None` is a row that names no namespace —
/// either one still at the narrow width, or one widened with SQL `NULL`.
///
/// `NULL` rather than a reserved string on purpose. An earlier attempt used `""` and claimed no
/// real schema could be named that; `CREATE SCHEMA ""` is accepted, so an ordinary
/// `ALTER TABLE "".t ENABLE ROW LEVEL SECURITY` wrote a row indistinguishable from a widened legacy
/// one and locked every table named `t`, in every namespace, out of every non-superuser session.
/// A value outside the domain of schema names cannot be reached by naming a schema, so the claim
/// stops needing to be made.
fn decode_rls_row(bytes: &[u8]) -> Result<(String, Option<String>), Error> {
    let row = row::decode(bytes, &RLS_CATALOG_SCHEMA)
        .map_or_else(|_| row::decode(bytes, &RLS_CATALOG_SCHEMA_LEGACY), Ok)?;
    let table = match row.first() {
        Some(ast::Value::Text(t)) => t.clone(),
        _ => return Err(Error::Internal("RLS catalog row has no table".to_owned())),
    };
    // `_` covers both shapes of "no namespace recorded": a narrow row with no second column, and
    // a widened one holding `NULL`.
    let schema = match row.get(1) {
        Some(ast::Value::Text(s)) => Some(s.clone()),
        _ => None,
    };
    Ok((table, schema))
}

/// Look up the RLS catalog table, creating it (lazily) if it does not exist yet.
fn ensure_rls_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    if let Some(schema) = engine.lookup_table_as_of(txn, RLS_CATALOG)? {
        if schema.columns.len() < RLS_CATALOG_SCHEMA.len() {
            upgrade_narrow_catalog(engine, txn, schema.id, &[("schema", true)], |bytes| {
                let (table, row_schema) = decode_rls_row(bytes)?;
                // A legacy marker is widened WITHOUT inventing a namespace. Naming one here would
                // be a blanket rewrite of every row in the catalog, triggered by enabling RLS on
                // any unrelated table, and it would turn "matches any schema" into "matches
                // public" — silently unprotecting every pre-upgrade table outside it. The read is
                // deliberately wide for this catalog, so the rewrite has to preserve that width.
                Ok(vec![
                    ast::Value::Text(table),
                    row_schema.map_or(ast::Value::Null, ast::Value::Text),
                ])
            })?;
        }
        return Ok(schema.id);
    }
    let def = TableDef {
        schema: "public".to_owned(),
        name: RLS_CATALOG.to_owned(),
        columns: vec![
            ColumnDef {
                name: "table".to_owned(),
                ty: ColumnType::Text,
                nullable: false,
            },
            ColumnDef {
                name: "schema".to_owned(),
                ty: ColumnType::Text,
                // Nullable: a marker widened from before this column existed records no namespace,
                // and `NULL` is how "not recorded" is spelled without borrowing a schema name.
                nullable: true,
            },
        ],
    };
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// Remove `schema.table`'s RLS marker, returning whether one was present.
///
/// Matches the schema as well as the name, so dropping `app.t` cannot clear the marker protecting
/// `public.t`. A legacy row (no schema recorded) is cleared only for the default namespace — see
/// [`RLS_CATALOG_SCHEMA_LEGACY`].
fn clear_rls_marker(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, RLS_CATALOG)? else {
        return Ok(false);
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let (name, row_schema) = decode_rls_row(&bytes)?;
        if name != table {
            continue;
        }
        let mine = row_schema.map_or_else(
            || schema == nusadb_core::engine::PUBLIC_SCHEMA,
            |s| s == schema,
        );
        if mine {
            victims.push(tid);
        }
    }
    let present = !victims.is_empty();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(present)
}

/// Enable or disable row-level security for `schema.table` in the RLS catalog. Idempotent: the
/// marker is cleared first, so enabling an already-enabled table never duplicates the row.
///
/// An `ALTER TABLE` that toggles row security refuses first when a marker recorded before
/// namespaces covers this table — see [`covered_by_unrecorded_namespace`]. That check is the
/// statement's, not this function's: the `DROP TABLE` cascade calls here too, and must still be
/// able to clear the marker.
pub(super) fn set_table_rls(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    enabled: bool,
) -> Result<(), Error> {
    clear_rls_marker(engine, txn, schema, table)?;
    if enabled {
        let cat = ensure_rls_catalog(engine, txn)?;
        let bytes = row::encode(
            &[
                ast::Value::Text(table.to_owned()),
                ast::Value::Text(schema.to_owned()),
            ],
            &RLS_CATALOG_SCHEMA,
        )?;
        engine.insert(txn, cat, &bytes)?;
    }
    Ok(())
}

/// Whether a marker naming no namespace covers `table`.
///
/// Such a row predates the schema column and is read as covering every namespace, which is what
/// keeps a pre-upgrade table protected. Toggling row security for one of them cannot be answered:
/// clearing the row unprotects the others it covers, and adding beside it leaves the table
/// protected anyway.
///
/// The refusal that follows from that belongs to `ALTER TABLE … {ENABLE|DISABLE} ROW LEVEL
/// SECURITY` and to nothing else. Putting it inside [`set_table_rls`] also refused the `DROP TABLE`
/// cascade, which is not a statement about row security — and since `clear_rls_marker` retires an
/// unrecorded row when the default namespace is dropped, that was the one path out of the state.
/// Blocking it left every same-named table undroppable with both documented remedies unreachable.
pub(super) fn covered_by_unrecorded_namespace(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, RLS_CATALOG)? else {
        return Ok(false);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let (name, row_schema) = decode_rls_row(&bytes)?;
        if name == table && row_schema.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether row-level security is enabled on `table`, read under `txn`'s snapshot.
///
/// Used by the analyzer's [`Catalog::rls_enabled`](crate::Catalog::rls_enabled) adapters. Cheap when
/// no table has ever enabled RLS — the catalog table does not exist, so this returns `false` after
/// one lookup.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn rls_table_enabled(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, RLS_CATALOG)? else {
        return Ok(false);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let (name, row_schema) = decode_rls_row(&bytes)?;
        // A legacy row names no schema and matches any, which keeps a protected table protected.
        // See `RLS_CATALOG_SCHEMA_LEGACY` for why reading and clearing differ here.
        if name == table && row_schema.is_none_or(|s| s == schema) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Engine-scoped catalog of the tables whose owner is subject to their row-level security policies
/// (`ALTER TABLE ... FORCE ROW LEVEL SECURITY`). Two text columns `(schema, table)`, created
/// lazily; a row's presence means forced. Kept apart from the enabled markers in [`RLS_CATALOG`]
/// so the shape of those is unchanged.
const RLS_FORCE_CATALOG: &str = "nusadb_rls_force";

/// `(schema, table)` text schema of the force catalog.
const RLS_FORCE_SCHEMA: [ColumnType; 2] = [ColumnType::Text; 2];

/// The force rows of `schema.table` (every table of `schema` when `table` is `None`).
fn rls_force_rows(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: Option<&str>,
) -> Result<Vec<Tid>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, RLS_FORCE_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let [ast::Value::Text(s), ast::Value::Text(t)] =
            row::decode(&bytes, &RLS_FORCE_SCHEMA)?.as_slice()
            && s == schema
            && table.is_none_or(|table| table == t)
        {
            found.push(tid);
        }
    }
    Ok(found)
}

/// Record whether `schema.table`'s owner is subject to its policies (`FORCE` / `NO FORCE ROW
/// LEVEL SECURITY`). Idempotent. `NO FORCE` on a table never forced writes nothing.
pub(super) fn set_table_rls_force(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    force: bool,
) -> Result<(), Error> {
    let rows = rls_force_rows(engine, txn, schema, Some(table))?;
    if !rows.is_empty() {
        let Some(cat) = engine.lookup_table_as_of(txn, RLS_FORCE_CATALOG)? else {
            return Ok(());
        };
        for tid in rows {
            engine.delete(txn, cat.id, tid)?;
        }
    }
    if force {
        let cat = match engine.lookup_table_as_of(txn, RLS_FORCE_CATALOG)? {
            Some(cat) => cat.id,
            None => create_catalog_table(
                engine,
                txn,
                &TableDef {
                    schema: nusadb_core::engine::PUBLIC_SCHEMA.to_owned(),
                    name: RLS_FORCE_CATALOG.to_owned(),
                    columns: ["schema", "table"]
                        .into_iter()
                        .map(|name| ColumnDef {
                            name: name.to_owned(),
                            ty: ColumnType::Text,
                            nullable: false,
                        })
                        .collect(),
                },
            )?,
        };
        let bytes = row::encode(
            &[
                ast::Value::Text(schema.to_owned()),
                ast::Value::Text(table.to_owned()),
            ],
            &RLS_FORCE_SCHEMA,
        )?;
        engine.insert(txn, cat, &bytes)?;
    }
    Ok(())
}

/// Forget the force rows of every table of `schema`, which is being dropped.
fn forget_rls_force_in_schema(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
) -> Result<(), Error> {
    let rows = rls_force_rows(engine, txn, schema, None)?;
    if let Some(cat) = engine.lookup_table_as_of(txn, RLS_FORCE_CATALOG)? {
        for tid in rows {
            engine.delete(txn, cat.id, tid)?;
        }
    }
    Ok(())
}

/// Whether `schema.table`'s owner is subject to its row-level security policies (`FORCE ROW LEVEL
/// SECURITY`), read under `txn`'s snapshot.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn rls_table_forced(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
) -> Result<bool, Error> {
    Ok(!rls_force_rows(engine, txn, schema, Some(table))?.is_empty())
}

/// Whether row-level security filters a non-superuser session's statements on `schema.table`.
///
/// It does when it is enabled on the table and the session is not its owner (itself or through a
/// role whose privileges it inherits), or the table is forced. `owns` answers the ownership
/// question and is asked only when it decides.
///
/// This is what the analyzer's [`Catalog::rls_enabled`](crate::Catalog::rls_enabled) adapters
/// answer.
///
/// # Errors
/// Propagates storage/decode errors and those of `owns`.
pub fn rls_filters_session(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    owns: impl FnOnce(&str) -> Result<bool, Error>,
) -> Result<bool, Error> {
    if !rls_table_enabled(engine, txn, schema, table)? {
        return Ok(false);
    }
    if rls_table_forced(engine, txn, schema, table)? {
        return Ok(true);
    }
    Ok(!owns(&format!("{schema}.{table}"))?)
}

/// Engine-scoped system catalog of row-level-security policies. Seven text columns:
/// `(table, name, command, roles, using, check, permissive)`, created lazily. `roles` is a
/// comma-joined list (empty = `PUBLIC`); `using`/`check` are canonical SQL (empty = absent);
/// `permissive` is `"t"` for a permissive policy or `"f"` for a restrictive one.
pub(super) const POLICY_CATALOG: &str = "nusadb_policies";

/// `(table, name, command, roles, using, check, permissive)` text schema of the policy catalog.
const POLICY_CATALOG_SCHEMA: [ColumnType; 8] = [ColumnType::Text; 8];

/// The pre-`schema` seven-column schema, kept for reading rows written before the upgrade.
///
/// A legacy row is read as belonging to the default namespace, and that is provable rather than
/// assumed: the only writer is `CREATE POLICY`, whose analyzer resolves its table through
/// `Catalog::lookup_table`, which reaches the public namespace and no other. A policy on a table
/// outside it could not be created — the parser refused a qualifier, and an unqualified name never
/// left `public` on this path.
const POLICY_CATALOG_SCHEMA_LEGACY: [ColumnType; 7] = [ColumnType::Text; 7];

/// One policy-catalog row, with the schema column appended for a legacy row.
fn decode_policy_row(bytes: &[u8]) -> Result<Vec<ast::Value>, Error> {
    row::decode(bytes, &POLICY_CATALOG_SCHEMA).or_else(|_| {
        let mut row = row::decode(bytes, &POLICY_CATALOG_SCHEMA_LEGACY)?;
        row.push(ast::Value::Text(
            nusadb_core::engine::PUBLIC_SCHEMA.to_owned(),
        ));
        Ok(row)
    })
}

/// Whether a decoded policy row belongs to `schema.table`.
fn policy_row_is_for(row: &[ast::Value], schema: &str, table: &str) -> bool {
    matches!((row.first(), row.get(7)),
        (Some(ast::Value::Text(t)), Some(ast::Value::Text(s))) if t == table && s == schema)
}

/// Look up the policy catalog table, creating it (lazily) if it does not exist yet.
fn ensure_policy_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    if let Some(schema) = engine.lookup_table_as_of(txn, POLICY_CATALOG)? {
        if schema.columns.len() < POLICY_CATALOG_SCHEMA.len() {
            upgrade_narrow_catalog(
                engine,
                txn,
                schema.id,
                &[("schema", false)],
                decode_policy_row,
            )?;
        }
        return Ok(schema.id);
    }
    let columns = [
        "table",
        "name",
        "command",
        "roles",
        "using",
        "check",
        "permissive",
        "schema",
    ]
    .into_iter()
    .map(|name| ColumnDef {
        name: name.to_owned(),
        ty: ColumnType::Text,
        nullable: false,
    })
    .collect();
    let def = TableDef {
        schema: "public".to_owned(),
        name: POLICY_CATALOG.to_owned(),
        columns,
    };
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// Remove the `(schema, table, name)` policy row, returning whether one was present.
fn delete_policy_row(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    name: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, POLICY_CATALOG)? else {
        return Ok(false);
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = decode_policy_row(&bytes)?;
        if policy_row_is_for(&row, schema, table)
            && matches!(row.get(1), Some(ast::Value::Text(n)) if n == name)
        {
            victims.push(tid);
        }
    }
    let present = !victims.is_empty();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    let key = policy_binding_key(schema, table, name);
    forget_with_note(engine, txn, POLICY_BINDINGS_CATALOG, &key)?;
    delete_view_def(engine, txn, DANGLING_POLICIES_CATALOG, &key)?;
    Ok(present)
}

/// Remove every RLS policy declared on `table`. Called when the table is dropped so its
/// policies are not orphaned in the catalog — otherwise a later same-named table fails to re-create a
/// policy of the same name ("policy already exists"), breaking idempotent migrations.
pub(super) fn delete_policies_for_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, POLICY_CATALOG)? else {
        return Ok(());
    };
    let mut victims = Vec::new();
    let mut names = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = decode_policy_row(&bytes)?;
        if policy_row_is_for(&row, schema, table) {
            victims.push(tid);
            if let Some(ast::Value::Text(name)) = row.get(1) {
                names.push(name.clone());
            }
        }
    }
    drop(scan);
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    for name in names {
        let key = policy_binding_key(schema, table, &name);
        forget_with_note(engine, txn, POLICY_BINDINGS_CATALOG, &key)?;
        delete_view_def(engine, txn, DANGLING_POLICIES_CATALOG, &key)?;
    }
    Ok(())
}

/// `ALTER TABLE … RENAME TO`: re-key every policy of `schema.old` to `schema.new`, so the renamed
/// table keeps its policies and the old name carries none.
pub(super) fn rename_policies_for_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, POLICY_CATALOG)? else {
        return Ok(());
    };
    let mut moving = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = decode_policy_row(&bytes)?;
        if policy_row_is_for(&row, schema, old) {
            moving.push((tid, row));
        }
    }
    drop(scan);
    for (tid, mut row) in moving {
        engine.delete(txn, cat.id, tid)?;
        if let Some(table) = row.first_mut() {
            *table = ast::Value::Text(new.to_owned());
        }
        // The policy keeps the names it was bound to.
        if let Some(ast::Value::Text(name)) = row.get(1) {
            move_policy_records(
                engine,
                txn,
                &policy_binding_key(schema, old, name),
                &policy_binding_key(schema, new, name),
            )?;
        }
        // `decode_policy_row` appends the schema to a legacy row, so every row re-encodes at the
        // current width.
        let bytes = row::encode(&row, &POLICY_CATALOG_SCHEMA)?;
        engine.insert(txn, cat.id, &bytes)?;
    }
    Ok(())
}

/// The `(schema, table, policy)` of every row-level security policy whose role list can be read as
/// naming the role `name` (see [`crate::rbac::role_list_may_name`]), read as `txn` reads.
pub(super) fn policies_naming_role(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Vec<(String, String, String)>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, POLICY_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if !crate::rbac::may_name(&bytes, name) {
            continue;
        }
        let row = decode_policy_row(&bytes)?;
        if let (
            Some(ast::Value::Text(table)),
            Some(ast::Value::Text(policy)),
            Some(ast::Value::Text(roles)),
            Some(ast::Value::Text(schema)),
        ) = (row.first(), row.get(1), row.get(3), row.get(7))
            && !roles.is_empty()
            && crate::rbac::role_list_may_name(&split_role_list(roles), name)
        {
            found.push((schema.clone(), table.clone(), policy.clone()));
        }
    }
    Ok(found)
}

/// The entries of a policy's stored role list: the names it was given, joined by commas.
pub(super) fn split_role_list(roles: &str) -> Vec<String> {
    roles.split(',').map(str::to_owned).collect()
}

/// `ALTER ROLE ... RENAME TO`: every policy whose role list names the role `old` names `new` in its
/// place. A row an earlier release wrote keeps its width.
///
/// A list that a role created by an earlier release with a comma in its name can be read in (see
/// [`crate::rbac::role_list_is_ambiguous`]) is not rewritten: putting `new` into it would change
/// how its other entries read. The rename is refused (`2BP01`) until the policy is given its roles
/// again with `ALTER POLICY ... TO`.
pub(super) fn rename_role_in_policies(
    engine: &dyn StorageEngine,
    txn: TxnId,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, POLICY_CATALOG)? else {
        return Ok(());
    };
    let mut role_names: Option<Vec<String>> = None;
    let mut unclear = Vec::new();
    let mut rewrites = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if !crate::rbac::may_name(&bytes, old) {
            continue;
        }
        let (mut row, width): (Vec<ast::Value>, &[ColumnType]) =
            match row::decode(&bytes, &POLICY_CATALOG_SCHEMA) {
                Ok(row) => (row, &POLICY_CATALOG_SCHEMA),
                Err(_) => (
                    row::decode(&bytes, &POLICY_CATALOG_SCHEMA_LEGACY)?,
                    &POLICY_CATALOG_SCHEMA_LEGACY,
                ),
            };
        let policy = match (row.first(), row.get(1), row.get(7)) {
            (Some(ast::Value::Text(table)), Some(ast::Value::Text(name)), schema) => {
                let schema = match schema {
                    Some(ast::Value::Text(schema)) => schema.as_str(),
                    _ => nusadb_core::PUBLIC_SCHEMA,
                };
                format!("policy `{name}` on table `{schema}.{table}`")
            },
            _ => String::new(),
        };
        let Some(ast::Value::Text(roles)) = row.get_mut(3) else {
            continue;
        };
        let listed = split_role_list(roles);
        if roles.is_empty() || !crate::rbac::role_list_may_name(&listed, old) {
            continue;
        }
        if roles.contains(',') {
            if role_names.is_none() {
                role_names = Some(
                    crate::rbac::all_roles(engine, txn)?
                        .into_iter()
                        .map(|r| r.name)
                        .collect(),
                );
            }
            let names = role_names.as_deref().unwrap_or_default();
            if old.contains(',')
                || crate::rbac::role_list_is_ambiguous(&listed, names.iter().map(String::as_str))
            {
                unclear.push(policy);
                continue;
            }
        }
        *roles = listed
            .iter()
            .map(|role| if role == old { new } else { role.as_str() })
            .collect::<Vec<_>>()
            .join(",");
        rewrites.push((tid, row::encode(&row, width)?));
    }
    drop(scan);
    if !unclear.is_empty() {
        return Err(Error::DependentObjects(format!(
            "cannot rename role `{old}`: the role list of {} can also be read with a comma \
             inside a role name; give the policy its roles again with ALTER POLICY ... TO, \
             leaving out the role whose name holds a comma, first",
            unclear.join(", ")
        )));
    }
    for (tid, bytes) in rewrites {
        engine.update(txn, cat.id, tid, &bytes)?;
    }
    Ok(())
}

/// `CREATE POLICY`: persist a validated policy. A duplicate name on the same table is a
/// (standard SQL) error, so a policy is never silently overwritten. When `p.replace` is set (an
/// `ALTER POLICY` lowered to a row rewrite), any existing policy of the same name is dropped first.
///
/// The roles the policy names are held shared for the rest of the transaction (see
/// [`crate::rbac::claim_role_names`]), so a `DROP ROLE` of one of them in another open transaction
/// and this statement do not both commit: whichever comes second is refused with `40001`. A role
/// the statement names must exist as last committed (`42704`, as `GRANT` refuses it); an `ALTER
/// POLICY` without `TO` keeps the policy's list as it is, a role no longer there included.
fn run_create_policy(
    p: &crate::planner::CreatePolicyPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    crate::rbac::claim_role_names(
        engine,
        txn,
        p.roles.iter().map(String::as_str),
        nusadb_core::engine::RowLockMode::Shared,
    )?;
    if p.roles_named {
        for name in &p.roles {
            if !crate::rbac::role_exists(engine, txn, name)? {
                return Err(Error::ObjectNotFound(format!(
                    "role `{name}` does not exist"
                )));
            }
        }
    }
    let cat = ensure_policy_catalog(engine, txn)?;
    // A policy found reading a dropped object stays so while `ALTER POLICY` keeps both its texts.
    let key = policy_binding_key(&p.schema, &p.table, &p.name);
    let texts = policy_texts(p.using.as_deref(), p.check.as_deref());
    let still_dangling = p.replace
        && load_view_def(engine, txn, DANGLING_POLICIES_CATALOG, &key)?.as_deref()
            == Some(texts.as_str());
    if p.replace {
        delete_policy_row(engine, txn, &p.schema, &p.table, &p.name)?;
    } else if lookup_policies_for(engine, txn, &p.schema, &p.table)?
        .iter()
        .any(|existing| existing.name == p.name)
    {
        return Err(Error::ObjectExists(format!(
            "policy `{}` already exists on `{}`",
            p.name, p.table
        )));
    }
    let row = [
        ast::Value::Text(p.table.clone()),
        ast::Value::Text(p.name.clone()),
        ast::Value::Text(p.command.as_str().to_owned()),
        ast::Value::Text(p.roles.join(",")),
        ast::Value::Text(p.using.clone().unwrap_or_default()),
        ast::Value::Text(p.check.clone().unwrap_or_default()),
        ast::Value::Text(if p.permissive { "t" } else { "f" }.to_owned()),
        ast::Value::Text(p.schema.clone()),
    ];
    let bytes = row::encode(&row, &POLICY_CATALOG_SCHEMA)?;
    engine.insert(txn, cat, &bytes)?;
    store_policy_bindings(engine, txn, p)?;
    // What the predicates read is held until the transaction ends, so a drop of it beside this one
    // fails.
    let predicates: Vec<&str> = [p.using.as_deref(), p.check.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    drop_deps::hold_what_a_policy_reads(
        engine,
        txn,
        &p.schema,
        &p.table,
        &predicates,
        &p.bindings,
    )?;
    if still_dangling {
        store_view_def(engine, txn, DANGLING_POLICIES_CATALOG, &key, &texts)?;
    }
    Ok(if p.replace {
        ExecutionResult::PolicyAltered
    } else {
        ExecutionResult::PolicyCreated
    })
}

/// `DROP POLICY [IF EXISTS] name ON table`.
fn run_drop_policy(
    p: &crate::planner::DropPolicyPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let removed = delete_policy_row(engine, txn, &p.schema, &p.table, &p.name)?;
    if !removed && !p.if_exists {
        return Err(Error::ObjectNotFound(format!(
            "policy `{}` does not exist on `{}`",
            p.name, p.table
        )));
    }
    if !removed {
        crate::notice::skipped_missing(&format!(
            "policy \"{}\" for relation \"{}\"",
            p.name, p.table
        ));
    }
    Ok(ExecutionResult::PolicyDropped)
}

/// `ALTER POLICY name ON table RENAME TO new_name`: the policy keeps its command, roles and
/// predicates, and the names its predicates were bound to, under the new name. The new name must be
/// free on the table (`42710`, also when it is the policy's own name) and the policy must exist
/// (`42704`).
fn run_rename_policy(
    p: &crate::planner::RenamePolicyPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let cat = ensure_policy_catalog(engine, txn)?;
    let mut renaming = Vec::new();
    let mut taken = false;
    let mut scan = engine.scan(txn, cat)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = decode_policy_row(&bytes)?;
        if !policy_row_is_for(&row, &p.schema, &p.table) {
            continue;
        }
        match row.get(1) {
            Some(ast::Value::Text(name)) if *name == p.new_name => taken = true,
            Some(ast::Value::Text(name)) if *name == p.name => renaming.push((tid, row)),
            _ => {},
        }
    }
    drop(scan);
    if taken {
        return Err(Error::ObjectExists(format!(
            "policy `{}` already exists on `{}`",
            p.new_name, p.table
        )));
    }
    if renaming.is_empty() {
        return Err(Error::ObjectNotFound(format!(
            "policy `{}` does not exist on `{}`",
            p.name, p.table
        )));
    }
    for (tid, mut row) in renaming {
        if let Some(name) = row.get_mut(1) {
            *name = ast::Value::Text(p.new_name.clone());
        }
        // `decode_policy_row` appends the schema to a legacy row, so the row is written back at
        // the current width.
        let bytes = row::encode(&row, &POLICY_CATALOG_SCHEMA)?;
        engine.update(txn, cat, tid, &bytes)?;
    }
    // The policy keeps the names it was bound to; a record left under the new name by a policy
    // that is gone is not taken over.
    move_policy_records(
        engine,
        txn,
        &policy_binding_key(&p.schema, &p.table, &p.name),
        &policy_binding_key(&p.schema, &p.table, &p.new_name),
    )?;
    routine_deps::rename_policy(engine, txn, &p.schema, &p.table, &p.name, &p.new_name)?;
    Ok(ExecutionResult::PolicyAltered)
}

/// The row-level-security policies defined on `table`, read under `txn`'s snapshot. Used by the
/// analyzer's [`Catalog::lookup_policies`](crate::Catalog::lookup_policies) adapters.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn lookup_policies_for(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
) -> Result<Vec<crate::analyzer::PolicyDef>, Error> {
    Ok(
        policies_where(engine, txn, |s, t| s == schema && t == table)?
            .into_iter()
            .map(|(_, _, policy)| policy)
            .collect(),
    )
}

/// Every row-level-security policy, as `(schema, table, policy)`.
fn all_policies(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(String, String, crate::analyzer::PolicyDef)>, Error> {
    policies_where(engine, txn, |_, _| true)
}

/// The policies of the tables `wanted` takes (by schema and name), as `(schema, table, policy)`.
fn policies_where(
    engine: &dyn StorageEngine,
    txn: TxnId,
    wanted: impl Fn(&str, &str) -> bool,
) -> Result<Vec<(String, String, crate::analyzer::PolicyDef)>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, POLICY_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    // The names of the roles, read once and only when a role list holds more than one entry.
    let mut role_names: Option<Vec<String>> = None;
    let dangling = dangling_policies(engine, txn)?;
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = decode_policy_row(&bytes)?;
        if let [
            ast::Value::Text(t),
            ast::Value::Text(name),
            ast::Value::Text(command),
            ast::Value::Text(roles),
            ast::Value::Text(using),
            ast::Value::Text(check),
            ast::Value::Text(permissive),
            ast::Value::Text(row_schema),
        ] = row.as_slice()
            && wanted(row_schema, t)
        {
            let roles = if roles.is_empty() {
                Vec::new()
            } else {
                split_role_list(roles)
            };
            let roles_ambiguous = roles.len() > 1 && {
                if role_names.is_none() {
                    role_names = Some(
                        crate::rbac::all_roles(engine, txn)?
                            .into_iter()
                            .map(|r| r.name)
                            .collect(),
                    );
                }
                let names = role_names.as_deref().unwrap_or_default();
                crate::rbac::role_list_is_ambiguous(&roles, names.iter().map(String::as_str))
            };
            out.push((
                row_schema.clone(),
                t.clone(),
                crate::analyzer::PolicyDef {
                    name: name.clone(),
                    // Any value other than the restrictive marker `"f"` reads as permissive, so a policy
                    // is never accidentally treated as restrictive.
                    permissive: permissive != "f",
                    command: parse_policy_command(command),
                    roles,
                    roles_ambiguous,
                    using: (!using.is_empty()).then(|| using.clone()),
                    check: (!check.is_empty()).then(|| check.clone()),
                    dangling: dangling
                        .get(&policy_binding_key(row_schema, t, name))
                        .is_some_and(|texts| {
                            *texts
                                == policy_texts(
                                    (!using.is_empty()).then_some(using.as_str()),
                                    (!check.is_empty()).then_some(check.as_str()),
                                )
                        }),
                },
            ));
        }
    }
    Ok(out)
}

/// Decode a policy command keyword from its catalog text (unknown text defaults to `ALL`).
fn parse_policy_command(text: &str) -> ast::PolicyCommand {
    use ast::PolicyCommand as C;
    match text {
        "SELECT" => C::Select,
        "INSERT" => C::Insert,
        "UPDATE" => C::Update,
        "DELETE" => C::Delete,
        _ => C::All,
    }
}

/// Analyze `stmt`, a statement of the routine body running on this thread (see
/// [`function::running_body`]): its unqualified names resolve by the routine's record, never
/// through the session's search path or temporary schema (a procedure's body looks in the
/// temporary schema after its path); so does a trigger's action statement, by the trigger's
/// record. A statement that is neither's (a `DO` block run by a statement) resolves through the
/// session, as a statement does. An object the record binds a name to that no longer exists fails
/// the statement with an error naming the routine or trigger.
///
/// # Errors
/// Any analysis error.
fn analyze_routine_statement(
    stmt: ast::Statement,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<crate::planner::LogicalPlan, Error> {
    let catalog = ExecCatalog::for_routine_body(engine, txn);
    match function::running() {
        Some(running) => {
            running.note_made(&stmt, &catalog);
            crate::analyzer::protecting(running.protected, || {
                crate::analyzer::in_routine_body_of(
                    &catalog,
                    &running.names,
                    running.temporary(),
                    |body| crate::analyze(stmt, body),
                )
            })
            .map_err(|error| {
                crate::analyzer::explain_dropped(error, &catalog, &running.names, &running.label)
            })
        },
        None => crate::analyze(stmt, &catalog),
    }
}

/// The table the unqualified `name` means in a statement of the routine body running on this
/// thread, as [`analyze_routine_statement`] resolves it; for a statement that is no routine's, the
/// session's temporary table of the name, else the first schema of the session's search path
/// holding one.
///
/// # Errors
/// Propagates catalog errors.
fn routine_unqualified_table(
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<TableSchema>, Error> {
    let catalog = ExecCatalog::for_routine_body(engine, txn);
    match function::running() {
        Some(running) => crate::analyzer::in_routine_body_of(
            &catalog,
            &running.names,
            running.temporary(),
            |body| body.lookup_table(name),
        ),
        None => crate::analyzer::unqualified_table(name, &catalog),
    }
}

/// A minimal [`Catalog`] over a [`StorageEngine`] under one transaction, used to re-analyze a view's
/// stored SQL on `REFRESH`. Resolves base tables, non-materialized views, and — since the backing-index unification — the
/// engine's scannable indexes + ANALYZE stats, so the re-planned body gets the same index-scan
/// candidates a direct query would.
struct ExecCatalog<'a> {
    engine: &'a dyn StorageEngine,
    txn: TxnId,
    /// The role the enclosing statement runs as.
    ///
    /// A nested body — a trigger action, a `CALL`/`DO` block, a view being refreshed — is analyzed
    /// through this catalog, and it must be analyzed as the *same* role as the statement that
    /// reached it. Answering without it would make any nested body a superuser context:
    /// `DO $$ INSERT INTO nusadb_roles ... $$` would let any role write itself a superuser row.
    user: String,
    /// The role resolved for this statement's column checks.
    session: OnceCell<crate::rbac::ResolvedSession>,
    /// The `search_path` a stored definition is resolved through, for a catalog made by
    /// [`for_stored_definition`](Self::for_stored_definition); `None` for a statement's own text.
    stored_path: Option<Vec<String>>,
    /// The relations a materialized view's definition reads (see [`Self::reading`]); `None`
    /// resolves every name through the search path.
    bound: Option<matview_tables::Bindings>,
    /// What the unqualified names of a plain view's definition were bound to (see
    /// [`Self::binding`]); a name it does not hold resolves through the search path.
    names: Option<crate::analyzer::NameBindings>,
    /// Whether inheritance descendants that are temporary tables are passed over, every session's
    /// own too (see [`Self::passing_over_temporary_descendants`]).
    skip_temporary_descendants: bool,
    /// Whether the catalog resolves the statements of a routine body (see
    /// [`for_routine_body`](Self::for_routine_body)).
    routine_body: bool,
    /// The session's search path, once [`session_search_path`](Self::session_search_path) has
    /// read it: one statement's analysis reads it once.
    session_path: OnceCell<Vec<String>>,
    /// The sessions of the owners of the views the statement reads, for the relations their bodies
    /// read (see [`crate::analyzer::view_role`]).
    view_roles: crate::rbac::ViewRoleSessions,
}

impl<'a> ExecCatalog<'a> {
    /// Build a catalog bound to the running statement's role.
    fn new(engine: &'a dyn StorageEngine, txn: TxnId) -> Self {
        Self {
            engine,
            txn,
            user: session_ctx::current_user(),
            session: OnceCell::new(),
            stored_path: None,
            bound: None,
            names: None,
            skip_temporary_descendants: false,
            routine_body: false,
            session_path: OnceCell::new(),
            view_roles: crate::rbac::ViewRoleSessions::default(),
        }
    }

    /// A catalog for a statement of a routine body (a NusaScript function's, a procedure's, a
    /// trigger function's, a trigger's action or a `DO` block's), run as the role the enclosing
    /// statement runs as. It never applies the bindings or kept path of a stored definition; the
    /// names of a routine's body resolve by the routine's record, through the catalog
    /// [`analyze_routine_statement`] wraps this one in, and the rest through the session.
    fn for_routine_body(engine: &'a dyn StorageEngine, txn: TxnId) -> Self {
        Self {
            routine_body: true,
            ..Self::new(engine, txn)
        }
    }

    /// Whether names resolve as a routine body's: through the session, never through a stored
    /// definition's bindings or kept search path (see [`crate::analyzer::in_routine_body`]).
    fn follows_session(&self) -> bool {
        self.routine_body || crate::analyzer::in_routine_body()
    }

    /// The session's search path, as a statement of the session resolves through it.
    fn session_search_path(&self) -> Vec<String> {
        self.session_path
            .get_or_init(|| {
                let own = session_ctx::current_temp_schema();
                temp_schemas::visible_search_path(
                    self.engine,
                    function::search_path_for(
                        self.engine,
                        session_ctx::setting("search_path").as_deref(),
                        &self.user,
                    ),
                    own.as_deref(),
                    || crate::Catalog::is_superuser(self),
                )
            })
            .clone()
    }

    /// A catalog to resolve the stored definition of a materialized view under, on behalf of its
    /// `owner`: an unqualified name goes through `search_path` alone, never to a temporary table of
    /// the session that happens to run the statement, so the definition reads the tables it was
    /// written over whoever refreshes or maintains it. Another session's temporary schema stays as
    /// out of reach as it is for any statement.
    fn for_stored_definition(
        engine: &'a dyn StorageEngine,
        txn: TxnId,
        owner: String,
        search_path: Vec<String>,
    ) -> Self {
        Self {
            engine,
            txn,
            user: owner,
            session: OnceCell::new(),
            stored_path: Some(search_path),
            bound: None,
            names: None,
            skip_temporary_descendants: false,
            routine_body: false,
            session_path: OnceCell::new(),
            view_roles: crate::rbac::ViewRoleSessions::default(),
        }
    }

    /// Resolve a name that one of the relations `bound` records carries to that relation alone: a
    /// table or view of the name in another schema is passed over, and a table that is not the
    /// recorded one (it was dropped and made again) is not found. Descendants an inheritance parent
    /// is expanded into, and names no recorded relation carries, resolve as usual.
    fn reading(mut self, bound: matview_tables::Bindings) -> Self {
        self.bound = Some(bound);
        self
    }

    /// Resolve each unqualified name `names` holds in the schema it was bound to alone, as a plain
    /// view made with `names` reads it.
    fn binding(mut self, names: crate::analyzer::NameBindings) -> Self {
        self.names = Some(names);
        self
    }

    /// Pass over every inheritance descendant that is a temporary table: a view maintained as its
    /// base table is written never follows a session's temporary child, which only that session
    /// sees.
    const fn passing_over_temporary_descendants(mut self) -> Self {
        self.skip_temporary_descendants = true;
        self
    }
}

/// The session `cell` holds for one statement, resolving it on first use. A catalog keeps it so that
/// a statement's column checks share one read of the grants (see
/// [`ResolvedSession`](crate::rbac::ResolvedSession)).
fn statement_session<'c>(
    cell: &'c OnceCell<crate::rbac::ResolvedSession>,
    engine: &dyn StorageEngine,
    txn: TxnId,
    user: &str,
) -> Result<&'c crate::rbac::ResolvedSession, Error> {
    if let Some(session) = cell.get() {
        return Ok(session);
    }
    let session = crate::rbac::ResolvedSession::resolve(engine, txn, user)?;
    Ok(cell.get_or_init(|| session))
}

impl ExecCatalog<'_> {
    /// The role the relations analyzed now are read as: the statement's, or the owner of the view
    /// whose body is being analyzed.
    fn relation_role(&self) -> String {
        crate::analyzer::view_role().unwrap_or_else(|| self.user.clone())
    }

    /// The resolved session of [`Self::relation_role`].
    fn relation_session(
        &self,
    ) -> Result<std::borrow::Cow<'_, crate::rbac::ResolvedSession>, Error> {
        match crate::analyzer::view_role() {
            Some(role) if role != self.user => self
                .view_roles
                .session(self.engine, self.txn, &role)
                .map(std::borrow::Cow::Owned),
            _ => statement_session(&self.session, self.engine, self.txn, &self.user)
                .map(std::borrow::Cow::Borrowed),
        }
    }

    /// The resolved session that answers for an object of `kind`: a relation is read as
    /// [`Self::relation_role`], anything else (a function, a sequence, a schema) as the statement's
    /// role, as it is when the statement runs.
    fn session_for(
        &self,
        kind: crate::ast::ObjectKind,
    ) -> Result<std::borrow::Cow<'_, crate::rbac::ResolvedSession>, Error> {
        if kind == crate::ast::ObjectKind::Table {
            return self.relation_session();
        }
        statement_session(&self.session, self.engine, self.txn, &self.user)
            .map(std::borrow::Cow::Borrowed)
    }
}

impl crate::Catalog for ExecCatalog<'_> {
    fn catalog_for_stored_sql(&self) -> &dyn crate::Catalog {
        self
    }

    fn view_definer(&self, key: &str) -> Result<Option<String>, Error> {
        lookup_view_definer(self.engine, self.txn, key)
    }

    fn bound_relation(&self, name: &str) -> Option<String> {
        if self.follows_session() {
            return None;
        }
        self.names
            .as_ref()?
            .relation_schema(name)
            .map(str::to_owned)
    }

    fn bound_sequence(&self, name: &str) -> Option<String> {
        if self.follows_session() {
            return None;
        }
        self.names
            .as_ref()?
            .sequence_schema(name)
            .map(str::to_owned)
    }

    fn recorded_sequence_id(
        &self,
        schema: &str,
        name: &str,
    ) -> Option<crate::analyzer::SequenceMark> {
        if self.follows_session() {
            return None;
        }
        self.names.as_ref()?.identity_of(schema, name)
    }

    fn notes_sequences(&self) -> bool {
        !self.follows_session()
            && self
                .names
                .as_ref()
                .is_some_and(crate::analyzer::NameBindings::identities_noted)
    }

    // A definition read under its record calls the function its record names, and a function
    // name the record does not hold is the default schema's, as for a view. A routine body's names
    // are its own.
    fn bound_function(&self, name: &str) -> Option<String> {
        if self.follows_session() {
            return None;
        }
        let names = self.names.as_ref()?;
        Some(
            names
                .function_schema(name)
                .unwrap_or(nusadb_core::PUBLIC_SCHEMA)
                .to_owned(),
        )
    }

    // A definition read under its record names the type its record binds, and a type name the
    // record does not hold is the default schema's, as for a view. A definition read with no record
    // resolves through its own stored path (never the session's); a routine body's names are its
    // own.
    fn bound_type(&self, name: &str) -> Option<String> {
        if self.follows_session() {
            return None;
        }
        let names = self.names.as_ref()?;
        Some(
            names
                .type_schema(name)
                .unwrap_or(nusadb_core::PUBLIC_SCHEMA)
                .to_owned(),
        )
    }

    fn search_path(&self) -> Vec<String> {
        if self.follows_session() {
            return self.session_search_path();
        }
        self.stored_path
            .clone()
            .unwrap_or_else(|| vec![nusadb_core::PUBLIC_SCHEMA.to_owned()])
    }

    fn temp_schema(&self) -> Option<String> {
        if self.stored_path.is_some() && !self.follows_session() {
            return None;
        }
        session_ctx::current_temp_schema()
    }

    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        let own = session_ctx::current_temp_schema();
        temp_schemas::catalog_lookup_table(self.engine, self.txn, name, own.as_deref(), || {
            self.is_superuser()
        })
    }

    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
        let bound_id = match &self.bound {
            Some(bound)
                if !crate::analyzer::resolving_through_parent()
                    && !self.follows_session()
                    && bound.carries(name) =>
            {
                let Some(table) = bound
                    .tables
                    .iter()
                    .find(|table| table.schema == schema && table.name == name)
                else {
                    return Ok(None);
                };
                Some(table.id)
            },
            _ => None,
        };
        let own = session_ctx::current_temp_schema();
        let found = temp_schemas::catalog_lookup_table_in(
            self.engine,
            self.txn,
            schema,
            name,
            own.as_deref(),
            || self.is_superuser(),
        )?;
        Ok(found.filter(|table| bound_id.is_none_or(|id| table.id == id)))
    }

    fn list_indexes(&self, table: &str) -> Result<Vec<crate::IndexInfo>, Error> {
        catalog_list_indexes(self.engine, self.txn, table)
    }

    fn table_stats(&self, table: &str) -> Result<Option<nusadb_core::TableStats>, Error> {
        catalog_table_stats(self.engine, self.txn, table)
    }

    fn approx_row_count(&self, table: &str) -> Result<u64, Error> {
        catalog_approx_row_count(self.engine, self.txn, table)
    }

    fn list_indexes_in(&self, schema: &str, name: &str) -> Result<Vec<crate::IndexInfo>, Error> {
        catalog_list_indexes_in(self.engine, self.txn, schema, name)
    }

    fn table_stats_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<nusadb_core::TableStats>, Error> {
        catalog_table_stats_in(self.engine, self.txn, schema, name)
    }

    fn approx_row_count_in(&self, schema: &str, name: &str) -> Result<u64, Error> {
        catalog_approx_row_count_in(self.engine, self.txn, schema, name)
    }

    fn lookup_view(&self, name: &str) -> Result<Option<String>, Error> {
        if !self.follows_session()
            && self
                .bound
                .as_ref()
                .is_some_and(|bound| !bound.allows_view(name))
        {
            return Ok(None);
        }
        lookup_view_definition(self.engine, self.txn, name)
    }

    fn view_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        object_schema::filed_in(self.engine, self.txn, object_schema::VIEW, key)
    }

    fn sequence_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        object_schema::filed_in(self.engine, self.txn, object_schema::SEQUENCE, key)
    }

    fn has_instead_of_trigger(
        &self,
        name: &str,
        event: crate::ast::TriggerEvent,
    ) -> Result<bool, Error> {
        trigger::view_has_instead_of_trigger(self.engine, self.txn, name, event)
    }

    fn lookup_view_columns(&self, name: &str) -> Result<Vec<String>, Error> {
        lookup_view_columns(self.engine, self.txn, name)
    }

    fn lookup_view_check_option(&self, name: &str) -> Result<bool, Error> {
        lookup_view_check_option(self.engine, self.txn, name)
    }

    fn lookup_view_bindings(
        &self,
        key: &str,
        definition: &str,
    ) -> Result<Option<crate::analyzer::NameBindings>, Error> {
        lookup_view_bindings(self.engine, self.txn, key, definition)
    }

    fn lookup_policy_bindings(
        &self,
        schema: &str,
        table: &str,
        policy: &crate::PolicyDef,
    ) -> Result<Option<crate::analyzer::NameBindings>, Error> {
        lookup_policy_bindings(self.engine, self.txn, schema, table, policy)
    }

    fn sequence_in(&self, schema: &str, name: &str) -> Result<bool, Error> {
        sequence_in(self.engine, self.txn, schema, name)
    }

    fn sequence_id(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<crate::analyzer::SequenceMark>, Error> {
        sequence_id(self.engine, self.txn, schema, name)
    }

    fn lookup_function(&self, name: &str) -> Result<Option<crate::FunctionDef>, Error> {
        function::resolve_function_definition(
            self.engine,
            self.txn,
            &function::routine_search_path(self.search_path()),
            name,
        )
    }

    fn lookup_function_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<crate::FunctionDef>, Error> {
        function::lookup_function_definition_in(self.engine, self.txn, schema, name)
    }

    fn lookup_procedure(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> Result<Option<crate::analyzer::ProcedureDef>, Error> {
        procedure::lookup_procedure_def(
            self.engine,
            self.txn,
            schema,
            &function::routine_search_path(self.search_path()),
            name,
        )
    }

    fn any_inheritance(&self) -> Result<bool, Error> {
        inheritance::has_any(self.engine, self.txn)
    }

    fn inheritance_descendants(&self, table: &str) -> Result<Vec<String>, Error> {
        if self.skip_temporary_descendants {
            let mut below = inheritance::descendants(self.engine, self.txn, table)?;
            below.retain(|key| {
                !key.split_once('.')
                    .is_some_and(|(schema, _)| temp_schemas::is_temporary(self.engine, schema))
            });
            return Ok(below);
        }
        // The session's own temporary schema even for a stored definition: it is what keeps other
        // sessions' temporary children out.
        let own = session_ctx::current_temp_schema();
        session_inheritance_descendants(self.engine, self.txn, table, own.as_deref())
    }

    fn partition_key_columns(&self, table: &str) -> Result<Option<Vec<String>>, Error> {
        partition::parent_key_columns(self.engine, self.txn, table)
    }

    fn inheritance_fingerprint(&self) -> Result<u64, Error> {
        inheritance_partition_fingerprint(self.engine, self.txn)
    }

    fn partitions_to_prune(
        &self,
        parent: &str,
        constraints: &[crate::PruneConstraint],
    ) -> Result<Vec<String>, Error> {
        partitions_to_prune(self.engine, self.txn, parent, constraints)
    }

    fn lookup_composite(
        &self,
        name: &str,
    ) -> Result<Option<Vec<(String, crate::composite::FieldType)>>, Error> {
        lookup_composite(self.engine, self.txn, name)
    }

    fn lookup_composite_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        lookup_composite_column(self.engine, self.txn, schema, table, column)
    }

    fn lookup_enum_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        lookup_enum_column(self.engine, self.txn, schema, table, column)
    }

    fn enum_labels(&self, name: &str) -> Result<Option<Vec<String>>, Error> {
        lookup_enum(self.engine, self.txn, name)
    }

    fn domain_base_type(&self, name: &str) -> Result<Option<ColumnType>, Error> {
        domain_base_type(self.engine, self.txn, name)
    }

    fn type_schema(&self, key: &str) -> Result<Option<String>, Error> {
        type_schema(self.engine, self.txn, key)
    }

    fn type_identity(&self, key: &str) -> Result<Option<(String, String)>, Error> {
        type_identity(self.engine, self.txn, key)
    }

    // Access control, answered for the role in the `user` field: see the note on it.

    fn is_superuser(&self) -> bool {
        crate::rbac::principal(self.engine, self.txn, &self.relation_role())
            .is_ok_and(|principal| principal.superuser)
    }

    fn current_user(&self) -> String {
        self.user.clone()
    }

    fn policy_roles(&self) -> Result<Vec<String>, Error> {
        Ok(self.relation_session()?.privileged_roles().to_vec())
    }

    fn prepared_transactions(&self) -> Result<Vec<nusadb_core::PreparedTransaction>, Error> {
        self.engine.list_prepared().map_err(Into::into)
    }

    fn sessions(&self) -> Result<Vec<crate::sessions::SessionRow>, Error> {
        // A nested body runs inside the statement that reached it, whose connection is pinned.
        let session = statement_session(&self.session, self.engine, self.txn, &self.user)?;
        Ok(crate::sessions::visible_rows(
            session_ctx::connection_pid(),
            session,
        ))
    }

    fn rls_enabled(&self, schema: &str, name: &str) -> Result<bool, Error> {
        rls_filters_session(self.engine, self.txn, schema, name, |object| {
            self.owns_object(crate::ast::ObjectKind::Table, object)
        })
    }

    fn lookup_policies(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Vec<crate::analyzer::PolicyDef>, Error> {
        lookup_policies_for(self.engine, self.txn, schema, name)
    }

    fn has_privilege(
        &self,
        kind: crate::ast::ObjectKind,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        self.session_for(kind)?
            .has_privilege(self.engine, self.txn, kind, object, privilege)
    }

    fn has_column_privilege(
        &self,
        object: &str,
        column: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        self.relation_session()?.has_column_privilege(
            self.engine,
            self.txn,
            object,
            column,
            privilege,
        )
    }

    fn has_any_column_privilege(
        &self,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        self.relation_session()?
            .has_any_column_privilege(self.engine, self.txn, object, privilege)
    }

    fn may_grant_object(
        &self,
        kind: crate::ast::ObjectKind,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        statement_session(&self.session, self.engine, self.txn, &self.user)?.may_grant(
            self.engine,
            self.txn,
            kind,
            object,
            privilege,
        )
    }

    fn may_create_role(&self) -> Result<bool, Error> {
        crate::rbac::may_create_role(self.engine, self.txn, &self.user)
    }

    fn may_create_database(&self) -> Result<bool, Error> {
        crate::rbac::may_create_database(self.engine, self.txn, &self.user)
    }

    fn may_administer_role(&self, role: &str) -> Result<bool, Error> {
        crate::rbac::may_administer_role(self.engine, self.txn, &self.user, role)
    }

    fn may_assume_role(&self, role: &str) -> Result<bool, Error> {
        crate::rbac::may_assume_role(self.engine, self.txn, &self.user, role)
    }

    fn role_exists(&self, name: &str) -> Result<bool, Error> {
        Ok(name == crate::BOOTSTRAP_SUPERUSER
            || crate::rbac::lookup_role(self.engine, self.txn, name)?.is_some())
    }

    fn owns_object(&self, kind: crate::ast::ObjectKind, object: &str) -> Result<bool, Error> {
        self.session_for(kind)?
            .owns_object(self.engine, self.txn, kind, object)
    }
    fn object_owner(
        &self,
        kind: crate::ast::ObjectKind,
        schema: &str,
        name: &str,
    ) -> Result<String, Error> {
        crate::rbac::owner_of(self.engine, self.txn, kind, schema, name)
    }
    fn role_is_superuser(&self, role: &str) -> Result<bool, Error> {
        Ok(crate::rbac::role_is_superuser(self.engine, self.txn, role))
    }
}

/// A [`Catalog`](crate::Catalog) over a [`StorageEngine`] that re-analyzes a bound `EXECUTE`
/// statement under one transaction *as the session user*. Carrying the user is what keeps
/// `EXECUTE` from bypassing row-level security: `is_superuser`/`rls_enabled`/`lookup_policies`
/// resolve exactly as the wire's production catalog would for a direct query. Since the backing-index unification it also
/// reports the engine's scannable indexes + ANALYZE stats, so a direct [`Session`] query or an
/// `EXECUTE`d statement plans the same index scans the wire path does — a point-get by
/// `PRIMARY KEY`/`UNIQUE` is `O(log n)`, not a full-table `SeqScan`.
struct SessionCatalog<'a> {
    engine: &'a dyn StorageEngine,
    txn: TxnId,
    user: &'a str,
    /// The session's ordered `search_path` schemas (from `SET search_path`), so an unqualified name
    /// in a re-analyzed statement (`EXECUTE`, a direct [`Session`] call) resolves through them in
    /// order before `public`.
    search_path: Vec<String>,
    /// The session's `timezone` setting, handed to the analyzer's pin explicitly — the thread-local
    /// default would lag one statement behind a `SET TIME ZONE` (it is re-pinned only when the
    /// NEXT statement executes, after this analysis).
    timezone: Option<String>,
    /// The process id of the connection the statement runs for, from the settings the wire stamps
    /// ([`crate::CONNECTION_PID_SETTING`]); `None` for a session with no connection.
    pid: Option<u32>,
    /// The role resolved for this statement's column checks.
    session: OnceCell<crate::rbac::ResolvedSession>,
    /// The sessions of the owners of the views the statement reads, for the relations their bodies
    /// read (see [`crate::analyzer::view_role`]).
    view_roles: crate::rbac::ViewRoleSessions,
}

impl<'a> SessionCatalog<'a> {
    /// A catalog for one statement of `user`, analyzed under `txn`, for the session whose settings
    /// are `settings`.
    fn new(
        engine: &'a dyn StorageEngine,
        txn: TxnId,
        user: &'a str,
        search_path: Vec<String>,
        settings: &HashMap<String, String>,
    ) -> Self {
        Self {
            engine,
            txn,
            user,
            search_path,
            timezone: settings.get("timezone").cloned(),
            pid: settings
                .get(crate::CONNECTION_PID_SETTING)
                .and_then(|pid| pid.parse().ok()),
            session: OnceCell::new(),
            view_roles: crate::rbac::ViewRoleSessions::default(),
        }
    }

    /// The role the relations analyzed now are read as: the statement's, or the owner of the view
    /// whose body is being analyzed.
    fn relation_role(&self) -> String {
        crate::analyzer::view_role().unwrap_or_else(|| self.user.to_owned())
    }

    /// The resolved session of [`Self::relation_role`].
    fn relation_session(
        &self,
    ) -> Result<std::borrow::Cow<'_, crate::rbac::ResolvedSession>, Error> {
        match crate::analyzer::view_role() {
            Some(role) if role != self.user => self
                .view_roles
                .session(self.engine, self.txn, &role)
                .map(std::borrow::Cow::Owned),
            _ => statement_session(&self.session, self.engine, self.txn, self.user)
                .map(std::borrow::Cow::Borrowed),
        }
    }

    /// The resolved session that answers for an object of `kind` (see `ExecCatalog::session_for`).
    fn session_for(
        &self,
        kind: crate::ast::ObjectKind,
    ) -> Result<std::borrow::Cow<'_, crate::rbac::ResolvedSession>, Error> {
        if kind == crate::ast::ObjectKind::Table {
            return self.relation_session();
        }
        statement_session(&self.session, self.engine, self.txn, self.user)
            .map(std::borrow::Cow::Borrowed)
    }
}

impl crate::Catalog for SessionCatalog<'_> {
    fn catalog_for_stored_sql(&self) -> &dyn crate::Catalog {
        self
    }

    fn view_definer(&self, key: &str) -> Result<Option<String>, Error> {
        lookup_view_definer(self.engine, self.txn, key)
    }

    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        let own = self.temp_schema();
        temp_schemas::catalog_lookup_table(self.engine, self.txn, name, own.as_deref(), || {
            self.is_superuser()
        })
    }

    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
        let own = self.temp_schema();
        temp_schemas::catalog_lookup_table_in(
            self.engine,
            self.txn,
            schema,
            name,
            own.as_deref(),
            || self.is_superuser(),
        )
    }

    fn search_path(&self) -> Vec<String> {
        let own = self.temp_schema();
        temp_schemas::visible_search_path(
            self.engine,
            self.search_path.clone(),
            own.as_deref(),
            || self.is_superuser(),
        )
    }

    fn session_timezone(&self) -> Option<String> {
        self.timezone.clone()
    }

    fn list_indexes(&self, table: &str) -> Result<Vec<crate::IndexInfo>, Error> {
        catalog_list_indexes(self.engine, self.txn, table)
    }

    fn table_stats(&self, table: &str) -> Result<Option<nusadb_core::TableStats>, Error> {
        catalog_table_stats(self.engine, self.txn, table)
    }

    fn approx_row_count(&self, table: &str) -> Result<u64, Error> {
        catalog_approx_row_count(self.engine, self.txn, table)
    }

    fn list_indexes_in(&self, schema: &str, name: &str) -> Result<Vec<crate::IndexInfo>, Error> {
        catalog_list_indexes_in(self.engine, self.txn, schema, name)
    }

    fn table_stats_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<nusadb_core::TableStats>, Error> {
        catalog_table_stats_in(self.engine, self.txn, schema, name)
    }

    fn approx_row_count_in(&self, schema: &str, name: &str) -> Result<u64, Error> {
        catalog_approx_row_count_in(self.engine, self.txn, schema, name)
    }

    fn lookup_view(&self, name: &str) -> Result<Option<String>, Error> {
        lookup_view_definition(self.engine, self.txn, name)
    }

    fn view_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        object_schema::filed_in(self.engine, self.txn, object_schema::VIEW, key)
    }

    fn sequence_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        object_schema::filed_in(self.engine, self.txn, object_schema::SEQUENCE, key)
    }

    fn has_instead_of_trigger(
        &self,
        name: &str,
        event: crate::ast::TriggerEvent,
    ) -> Result<bool, Error> {
        trigger::view_has_instead_of_trigger(self.engine, self.txn, name, event)
    }

    fn lookup_view_columns(&self, name: &str) -> Result<Vec<String>, Error> {
        lookup_view_columns(self.engine, self.txn, name)
    }

    fn lookup_view_check_option(&self, name: &str) -> Result<bool, Error> {
        lookup_view_check_option(self.engine, self.txn, name)
    }

    fn lookup_view_bindings(
        &self,
        key: &str,
        definition: &str,
    ) -> Result<Option<crate::analyzer::NameBindings>, Error> {
        lookup_view_bindings(self.engine, self.txn, key, definition)
    }

    fn lookup_policy_bindings(
        &self,
        schema: &str,
        table: &str,
        policy: &crate::PolicyDef,
    ) -> Result<Option<crate::analyzer::NameBindings>, Error> {
        lookup_policy_bindings(self.engine, self.txn, schema, table, policy)
    }

    fn sequence_in(&self, schema: &str, name: &str) -> Result<bool, Error> {
        sequence_in(self.engine, self.txn, schema, name)
    }

    fn sequence_id(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<crate::analyzer::SequenceMark>, Error> {
        sequence_id(self.engine, self.txn, schema, name)
    }

    fn lookup_function(&self, name: &str) -> Result<Option<crate::FunctionDef>, Error> {
        function::resolve_function_definition(
            self.engine,
            self.txn,
            &function::routine_search_path(self.search_path()),
            name,
        )
    }

    fn lookup_function_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<crate::FunctionDef>, Error> {
        function::lookup_function_definition_in(self.engine, self.txn, schema, name)
    }

    fn lookup_procedure(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> Result<Option<crate::analyzer::ProcedureDef>, Error> {
        procedure::lookup_procedure_def(
            self.engine,
            self.txn,
            schema,
            &function::routine_search_path(self.search_path()),
            name,
        )
    }

    fn any_inheritance(&self) -> Result<bool, Error> {
        inheritance::has_any(self.engine, self.txn)
    }

    fn inheritance_descendants(&self, table: &str) -> Result<Vec<String>, Error> {
        let own = self.temp_schema();
        session_inheritance_descendants(self.engine, self.txn, table, own.as_deref())
    }

    fn partition_key_columns(&self, table: &str) -> Result<Option<Vec<String>>, Error> {
        partition::parent_key_columns(self.engine, self.txn, table)
    }

    fn inheritance_fingerprint(&self) -> Result<u64, Error> {
        inheritance_partition_fingerprint(self.engine, self.txn)
    }

    fn partitions_to_prune(
        &self,
        parent: &str,
        constraints: &[crate::PruneConstraint],
    ) -> Result<Vec<String>, Error> {
        partitions_to_prune(self.engine, self.txn, parent, constraints)
    }

    fn lookup_composite(
        &self,
        name: &str,
    ) -> Result<Option<Vec<(String, crate::composite::FieldType)>>, Error> {
        lookup_composite(self.engine, self.txn, name)
    }

    fn lookup_composite_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        lookup_composite_column(self.engine, self.txn, schema, table, column)
    }

    fn lookup_enum_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        lookup_enum_column(self.engine, self.txn, schema, table, column)
    }

    fn enum_labels(&self, name: &str) -> Result<Option<Vec<String>>, Error> {
        lookup_enum(self.engine, self.txn, name)
    }

    fn domain_base_type(&self, name: &str) -> Result<Option<ColumnType>, Error> {
        domain_base_type(self.engine, self.txn, name)
    }

    fn type_schema(&self, key: &str) -> Result<Option<String>, Error> {
        type_schema(self.engine, self.txn, key)
    }

    fn type_identity(&self, key: &str) -> Result<Option<(String, String)>, Error> {
        type_identity(self.engine, self.txn, key)
    }

    fn is_superuser(&self) -> bool {
        // The bootstrap user is a superuser unconditionally; any other role is one only if the
        // catalog says so, directly or through a membership. A catalog read that fails answers
        // `false`, which is the restrictive direction for every caller.
        crate::rbac::principal(self.engine, self.txn, &self.relation_role())
            .is_ok_and(|principal| principal.superuser)
    }

    fn current_user(&self) -> String {
        self.user.to_owned()
    }

    fn policy_roles(&self) -> Result<Vec<String>, Error> {
        Ok(self.relation_session()?.privileged_roles().to_vec())
    }

    fn prepared_transactions(&self) -> Result<Vec<nusadb_core::PreparedTransaction>, Error> {
        self.engine.list_prepared().map_err(Into::into)
    }

    fn sessions(&self) -> Result<Vec<crate::sessions::SessionRow>, Error> {
        let session = statement_session(&self.session, self.engine, self.txn, self.user)?;
        Ok(crate::sessions::visible_rows(self.pid, session))
    }

    fn has_privilege(
        &self,
        kind: crate::ast::ObjectKind,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        self.session_for(kind)?
            .has_privilege(self.engine, self.txn, kind, object, privilege)
    }

    fn has_column_privilege(
        &self,
        object: &str,
        column: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        self.relation_session()?.has_column_privilege(
            self.engine,
            self.txn,
            object,
            column,
            privilege,
        )
    }

    fn has_any_column_privilege(
        &self,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        self.relation_session()?
            .has_any_column_privilege(self.engine, self.txn, object, privilege)
    }

    fn may_grant_object(
        &self,
        kind: crate::ast::ObjectKind,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        statement_session(&self.session, self.engine, self.txn, self.user)?.may_grant(
            self.engine,
            self.txn,
            kind,
            object,
            privilege,
        )
    }

    fn may_create_role(&self) -> Result<bool, Error> {
        crate::rbac::may_create_role(self.engine, self.txn, self.user)
    }

    fn may_create_database(&self) -> Result<bool, Error> {
        crate::rbac::may_create_database(self.engine, self.txn, self.user)
    }

    fn may_administer_role(&self, role: &str) -> Result<bool, Error> {
        crate::rbac::may_administer_role(self.engine, self.txn, self.user, role)
    }

    fn may_assume_role(&self, role: &str) -> Result<bool, Error> {
        crate::rbac::may_assume_role(self.engine, self.txn, self.user, role)
    }

    fn role_exists(&self, name: &str) -> Result<bool, Error> {
        Ok(name == crate::BOOTSTRAP_SUPERUSER
            || crate::rbac::lookup_role(self.engine, self.txn, name)?.is_some())
    }

    fn owns_object(&self, kind: crate::ast::ObjectKind, object: &str) -> Result<bool, Error> {
        self.session_for(kind)?
            .owns_object(self.engine, self.txn, kind, object)
    }
    fn object_owner(
        &self,
        kind: crate::ast::ObjectKind,
        schema: &str,
        name: &str,
    ) -> Result<String, Error> {
        crate::rbac::owner_of(self.engine, self.txn, kind, schema, name)
    }
    fn role_is_superuser(&self, role: &str) -> Result<bool, Error> {
        Ok(crate::rbac::role_is_superuser(self.engine, self.txn, role))
    }

    fn rls_enabled(&self, schema: &str, name: &str) -> Result<bool, Error> {
        rls_filters_session(self.engine, self.txn, schema, name, |object| {
            self.owns_object(crate::ast::ObjectKind::Table, object)
        })
    }

    fn lookup_policies(&self, schema: &str, name: &str) -> Result<Vec<crate::PolicyDef>, Error> {
        lookup_policies_for(self.engine, self.txn, schema, name)
    }
}

/// Replace every row of `table_id` with `rows`, encoded against `schema`. Used to refresh a view's
/// backing table in place (keeping its `TableId` stable).
fn replace_rows(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table_id: nusadb_core::TableId,
    schema: &[ColumnType],
    next_row: &mut dyn FnMut() -> Result<Option<Row>, Error>,
) -> Result<(), Error> {
    let mut old = Vec::new();
    let mut scan = engine.scan(txn, table_id)?;
    while let Some((tid, _)) = scan.try_next()? {
        old.push(tid);
    }
    for tid in old {
        engine.delete(txn, table_id, tid)?;
    }
    // Maintain the table's indexes for the re-inserted rows: a materialized view's backing
    // table can carry explicit indexes, and the refresh re-inserts every row under a new tid —
    // without re-indexing, an index scan would miss every refreshed row. (The deleted versions'
    // entries stay until VACUUM; stale-extra entries are visibility-filtered, only missing ones
    // lose rows.)
    let index_targets = match dml::schema_by_id(engine, txn, table_id)? {
        Some(table) => dml::secondary_index_targets(&table, engine, txn)?,
        None => Vec::new(),
    };
    while let Some(row) = next_row()? {
        let tid = engine.insert(txn, table_id, &row::encode(&row, schema)?)?;
        dml::insert_into_indexes(&index_targets, &row, tid, engine, txn)?;
    }
    Ok(())
}

/// Monotonic id for refresh spill file names (process-local uniqueness; not persisted).
static REFRESH_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Drop a materialized view's backing table and the indexes on it.
fn drop_backing_table(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    index_defs::forget_table(engine, txn, table.id)?;
    for def in engine.list_indexes_as_of(txn, table.id)? {
        if let Some(id) = engine.lookup_table_index(def.table, &def.name)? {
            engine.drop_index(txn, id)?;
        }
    }
    engine.drop_table(txn, table.id)?;
    // The tables the view was created over go with it: a table id is used again after a restart.
    matview_tables::forget(engine, txn, table.id)
}

/// A kind of relation. Tables, views, materialized views, sequences and indexes share one
/// namespace per schema, so a name holds at most one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Relation {
    /// A table.
    Table,
    /// A view.
    View,
    /// A materialized view.
    MaterializedView,
    /// A sequence.
    Sequence,
    /// An index.
    Index,
}

impl Relation {
    /// The kind, with its article, for a `"x" is not <kind>` diagnostic.
    pub(super) const fn with_article(self) -> &'static str {
        match self {
            Self::Table => "a table",
            Self::View => "a view",
            Self::MaterializedView => "a materialized view",
            Self::Sequence => "a sequence",
            Self::Index => "an index",
        }
    }
}

/// The relation the name `name` holds in `schema`, if any.
///
/// Views and sequences are filed by one text key (`schema.name`, the bare name in the default
/// schema), so a default-schema object whose own name holds a dot shares its key with an object of
/// another schema. Only the one filed in `schema` is this schema's (see [`filed_key_is`]). A
/// materialized view is filed the same way, and an index lives in its table's schema.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn relation_named(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<Option<Relation>, Error> {
    let key = crate::analyzer::qualified_display(schema, name);
    Ok(if is_materialized_view(engine, txn, schema, name)? {
        Some(Relation::MaterializedView)
    } else if filed_key_is(engine, txn, object_schema::VIEW, &key, schema)?
        && load_view_def(engine, txn, VIEW_CATALOG, &key)?.is_some()
    {
        Some(Relation::View)
    } else if engine.lookup_table_as_of_in(txn, schema, name)?.is_some() {
        Some(Relation::Table)
    } else if filed_key_is(engine, txn, object_schema::SEQUENCE, &key, schema)?
        && engine.lookup_sequence(&key)?.is_some()
    {
        Some(Relation::Sequence)
    } else if index_in_schema(engine, txn, schema, name)? {
        Some(Relation::Index)
    } else {
        None
    })
}

/// Whether the view or sequence (`kind`, an [`object_schema`] kind) filed under `key`, the key
/// `(schema, name)` makes, is `schema`'s. A key without a dot is the default schema's. A dotted key
/// is the schema's it was recorded in; one an earlier release filed without a record reads as
/// either, as it always did.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn filed_key_is(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: &str,
    key: &str,
    schema: &str,
) -> Result<bool, Error> {
    if !key.contains('.') {
        return Ok(true);
    }
    Ok(object_schema::filed_in(engine, txn, kind, key)?.is_none_or(|filed| filed == schema))
}

/// Whether an index named `name` is on a table of `schema`: a B-tree index the engine holds under
/// that schema, or a vector index of a table there. An index with no user table behind it is a
/// system catalog's, of the default schema.
fn index_in_schema(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<bool, Error> {
    if engine.lookup_index_in(schema, name)?.is_some() {
        return Ok(true);
    }
    if !vector_index_exists(engine, txn, name)? {
        return Ok(false);
    }
    let owners = comment::index_owners(engine, txn, None, name)?;
    Ok(if owners.is_empty() {
        schema == nusadb_core::PUBLIC_SCHEMA
    } else {
        owners.iter().any(|(owner, _)| owner == schema)
    })
}

/// Every `(schema, name)` whose view and sequence catalog key is `key`: the default schema's object
/// of that whole name, and for each dot in it, the object named by what follows the dot in the
/// schema named by what precedes it.
fn key_readings(key: &str) -> Vec<(String, String)> {
    let mut readings = vec![(nusadb_core::PUBLIC_SCHEMA.to_owned(), key.to_owned())];
    for (at, _) in key.match_indices('.') {
        let (schema, name) = (&key[..at], &key[at + 1..]);
        if schema != nusadb_core::PUBLIC_SCHEMA {
            readings.push((schema.to_owned(), name.to_owned()));
        }
    }
    readings
}

/// Whether the view and sequence catalog key `key` is held: a sequence or a type is filed under it,
/// or a relation of any schema it reads as (see [`key_readings`]) holds the name. A relation create
/// refuses such a key, so a name chosen for a new relation must avoid it.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn relation_key_taken(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<bool, Error> {
    if engine.lookup_sequence(key)?.is_some() || type_exists(engine, txn, key)? {
        return Ok(true);
    }
    for (schema, name) in key_readings(key) {
        if relation_named(engine, txn, &schema, &name)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The key-lock namespace in which creators of a name meet. No table is ever given this id (ids
/// are allocated upward from 1), so these locks share nothing with a real table's.
const NAME_LOCK_SPACE: nusadb_core::TableId = nusadb_core::TableId(u64::MAX - 102);

/// Take the name `name` of `namespace` for `txn` until it ends: a second transaction claiming it
/// meanwhile is refused (`40001`, the engine does not wait), so two creators of one name never
/// both find it free.
fn claim_name(
    engine: &dyn StorageEngine,
    txn: TxnId,
    namespace: &str,
    schema: &str,
    name: &str,
) -> Result<(), Error> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (namespace, schema, name).hash(&mut hasher);
    engine.lock_key(
        txn,
        NAME_LOCK_SPACE,
        hasher.finish(),
        nusadb_core::engine::RowLockMode::Exclusive,
    )?;
    Ok(())
}

/// The key-lock namespace in which the statements creating objects in a schema meet the statements
/// creating or dropping that schema. No table is ever given this id (ids are allocated upward from
/// 1), so these locks share nothing with a real table's.
const SCHEMA_LOCK_SPACE: nusadb_core::TableId = nusadb_core::TableId(u64::MAX - 104);

/// Take `schema` for `txn` until it ends, shared or exclusively.
fn lock_schema(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    mode: nusadb_core::engine::RowLockMode,
) -> Result<(), Error> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    schema.hash(&mut hasher);
    engine.lock_key(txn, SCHEMA_LOCK_SPACE, hasher.finish(), mode)?;
    Ok(())
}

/// The key-lock namespace in which the statements that drop or replace a plain view meet the
/// creation of a materialized view over it. No table is ever given this id (ids are allocated
/// upward from 1), so these locks share nothing with a real table's.
const VIEW_LOCK_SPACE: nusadb_core::TableId = nusadb_core::TableId(u64::MAX - 105);

/// Take the plain view filed under the catalog key `key` for `txn` until it ends: shared to create
/// a materialized view over it, exclusively to drop or replace it. Whichever comes second is
/// refused with `40001` (the engine does not wait).
///
/// # Errors
/// `40001` while another transaction holds the view in a conflicting mode.
pub(super) fn lock_view(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    mode: nusadb_core::engine::RowLockMode,
) -> Result<(), Error> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    engine.lock_key(txn, VIEW_LOCK_SPACE, hasher.finish(), mode)?;
    Ok(())
}

/// The key-lock namespace in which the statements that keep a definition noting a sequence meet
/// the statements dropping that sequence. No table is ever given this id (ids are allocated upward
/// from 1), so these locks share nothing with a real table's.
const SEQUENCE_LOCK_SPACE: nusadb_core::TableId = nusadb_core::TableId(u64::MAX - 108);

/// Take the sequence `name` of `schema` for `txn` until it ends: shared to keep a definition that
/// notes it, exclusively to drop it. Whichever comes second is refused with `40001` (the engine
/// does not wait).
///
/// # Errors
/// `40001` while another transaction holds the sequence in a conflicting mode.
pub(super) fn lock_sequence(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
    mode: nusadb_core::engine::RowLockMode,
) -> Result<(), Error> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (schema, name).hash(&mut hasher);
    engine.lock_key(txn, SEQUENCE_LOCK_SPACE, hasher.finish(), mode)?;
    Ok(())
}

/// Create a catalog table the SQL layer keeps (made the first time it is needed).
///
/// Two transactions that both find it missing may both try to make it; the one that comes second
/// finds it made and is refused with `40001`, so it can be retried and then sees the catalog,
/// rather than failing with an internal error.
///
/// # Errors
/// `40001` when another transaction made the catalog first; propagates storage errors.
pub(crate) fn create_catalog_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    def: &nusadb_core::engine::TableDef,
) -> Result<nusadb_core::TableId, Error> {
    match engine.create_table(txn, def) {
        Err(nusadb_core::Error::TableExists { .. }) => Err(Error::Coded {
            message: format!(
                "catalog \"{}\" was created by a concurrent transaction",
                def.name
            ),
            sqlstate: "40001",
        }),
        other => Ok(other?),
    }
}

/// Hold `schema` for an object `txn` creates in it, until `txn` ends, and require the schema to
/// exist.
///
/// Creators hold it shared, so they never refuse one another; `CREATE SCHEMA` and `DROP SCHEMA`
/// hold it exclusively ([`claim_schema_exclusively`]). Whichever comes second is refused with
/// `40001` (the engine does not wait), so no object is created in a schema while another
/// transaction drops it, or in one still being created that may yet roll back. The schema is looked
/// up once the claim is held, as last committed: one dropped by a transaction that committed after
/// this one's snapshot is gone. A session's temporary schema is no exception: its first temporary
/// table makes it before asking. Only its own session creates in a temporary schema; a statement
/// run with no session (internal work) is not refused.
///
/// # Errors
/// `40001` while another transaction is creating or dropping the schema; `3F000` when it does not
/// exist; `42P16` when it is another session's temporary schema; propagates storage errors.
pub(super) fn claim_schema(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
) -> Result<(), Error> {
    lock_schema(
        engine,
        txn,
        schema,
        nusadb_core::engine::RowLockMode::Shared,
    )?;
    if schema != nusadb_core::PUBLIC_SCHEMA && engine.lookup_schema(schema)?.is_none() {
        return Err(Error::SchemaNotFound {
            name: schema.to_owned(),
        });
    }
    if schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
        && session_ctx::current_temp_schema().is_some_and(|own| own != schema)
    {
        // A live session's schema is refused as any use of it is; one no session made (an earlier
        // release let a user name a schema so) takes no new objects either.
        temp_schemas::check_pinned(engine, txn, schema).map_err(temp_schemas::as_create_refusal)?;
        return Err(Error::Coded {
            message: format!(
                "cannot create objects in the temporary schema \"{schema}\" of another session"
            ),
            sqlstate: "42P16",
        });
    }
    Ok(())
}

/// Hold `schema` exclusively for `txn` until it ends, to create or drop it: a transaction creating
/// an object in it meanwhile is refused, and this is refused while one is (see [`claim_schema`]).
///
/// # Errors
/// `40001` while another transaction holds the schema; propagates storage errors.
pub(super) fn claim_schema_exclusively(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
) -> Result<(), Error> {
    lock_schema(
        engine,
        txn,
        schema,
        nusadb_core::engine::RowLockMode::Exclusive,
    )
}

/// The name `name` must be free in `schema` for a new relation of kind `kind`, and no relation of
/// another schema may be filed under the same key (see [`relation_named`]).
///
/// Types share the namespace of their schema with its relations: a table, view,
/// materialized view or sequence makes a row type of its name, so it may not take the name of a
/// type, and a composite type is a relation of its own, so no relation may take its name. (A type
/// may still take the name of a sequence, as in the reference.)
///
/// The name is claimed for the transaction first, under the key a type of the name claims too, and
/// read as last committed: a relation or type another transaction created after this one's
/// snapshot holds it as well, and one still being created holds the claim.
///
/// # Errors
/// `42P07` when a table, view, materialized view, sequence, index or composite type holds it;
/// `42710` when an enum or a domain holds the name of a relation with a row type; `40001` while
/// another transaction is creating a relation or type of the name; propagates storage errors.
pub(super) fn require_relation_name_free(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
    kind: Relation,
) -> Result<(), Error> {
    claim_schema(engine, txn, schema)?;
    require_claimed_name_free(engine, txn, schema, name, kind)
}

/// [`require_relation_name_free`] for the new name of a table that is renamed in `schema`, where
/// it already is: nothing new is made there, so the schema is held as a creator holds it but not
/// refused as another session's temporary schema (a superuser may rename a table there).
///
/// # Errors
/// As [`require_relation_name_free`].
pub(super) fn require_renamed_name_free(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<(), Error> {
    lock_schema(
        engine,
        txn,
        schema,
        nusadb_core::engine::RowLockMode::Shared,
    )?;
    // The schema may have been dropped since the statement was analyzed; once it is held, it is
    // looked up as last committed, as `claim_schema` does.
    if schema != nusadb_core::PUBLIC_SCHEMA && engine.lookup_schema(schema)?.is_none() {
        return Err(Error::SchemaNotFound {
            name: schema.to_owned(),
        });
    }
    require_claimed_name_free(engine, txn, schema, name, Relation::Table)
}

/// Hold the table `table`, which a rename names as `old` in `schema`, and require that it still
/// exists as last committed.
///
/// The statement found the table when it was analyzed, but another transaction may have dropped
/// it since. While that drop is in flight the table cannot be taken (`40001`, the engine does not
/// wait); once it has committed the table is gone (`42P01`).
///
/// # Errors
/// `40001` while another transaction holds the table; `42P01` when it no longer exists.
pub(super) fn hold_renamed_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: nusadb_core::TableId,
    schema: &str,
    old: &str,
) -> Result<(), Error> {
    engine.lock_table(
        txn,
        table,
        nusadb_core::engine::TableLockMode::AccessExclusive,
    )?;
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    match engine.lookup_table_as_of_in(txn, schema, old)? {
        Some(found) if found.id == table => Ok(()),
        _ => Err(Error::TableNotFound {
            name: crate::analyzer::qualified_display(schema, old),
        }),
    }
}

/// [`require_relation_name_free`], once `schema` is held.
fn require_claimed_name_free(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
    kind: Relation,
) -> Result<(), Error> {
    let key = crate::analyzer::qualified_display(schema, name);
    claim_name(engine, txn, "relation", "", &key)?;
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    let type_here = type_schema(engine, txn, &key)?.is_some_and(|held| held == schema);
    if relation_named(engine, txn, schema, name)?.is_some()
        || (type_here && composite_defined(engine, txn, &key)?)
    {
        return Err(Error::Coded {
            message: format!("relation \"{key}\" already exists"),
            sqlstate: "42P07",
        });
    }
    if type_here
        && matches!(
            kind,
            Relation::Table | Relation::View | Relation::MaterializedView | Relation::Sequence
        )
    {
        return Err(Error::ObjectExists(format!("type {name:?} already exists")));
    }
    // The catalogs of views, sequences, column defaults and grants file a relation by its key, so
    // a key holds one relation, whichever schema it reads as.
    for (other_schema, other) in key_readings(&key) {
        if (other_schema.as_str(), other.as_str()) != (schema, name)
            && relation_named(engine, txn, &other_schema, &other)?.is_some()
        {
            return Err(Error::Coded {
                message: format!(
                    "relation \"{name}\" cannot be created in schema \"{schema}\": relation \
                     \"{other}\" of schema \"{other_schema}\" is filed under the same name \
                     \"{key}\""
                ),
                sqlstate: "42P07",
            });
        }
    }
    Ok(())
}

/// Whether a relation holds `name` in `schema`, for `IF NOT EXISTS`: read as the create without it
/// reads, so a relation it would refuse makes the statement a no-op instead.
///
/// The name is claimed first and then read as last committed: a relation another transaction
/// committed after this one's snapshot holds it, and one still being created holds the claim.
///
/// # Errors
/// `40001` while another transaction is creating a relation of the name; propagates storage errors.
pub(super) fn relation_name_held(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<bool, Error> {
    claim_schema(engine, txn, schema)?;
    let key = crate::analyzer::qualified_display(schema, name);
    claim_name(engine, txn, "relation", "", &key)?;
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    Ok(relation_named(engine, txn, schema, name)?.is_some())
}

/// What `CREATE OR REPLACE` of a `kind` relation finds under the catalog key `name`. Returns the
/// owner of the object it replaces, or `None` when the name is free.
///
/// Every relation shares one namespace, so the name may hold a relation of another kind. Like the
/// object it would have replaced, that one needs its owner: a stranger is told `42501`, its owner
/// `42809`.
///
/// # Errors
/// [`Error::PermissionDenied`] when the session does not own the relation under the name;
/// [`Error::WrongObjectType`] when that relation is not of `kind`.
fn replace_target_owner(
    name: &str,
    schema: &str,
    kind: Relation,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<String>, Error> {
    let (schema, bare) = ownership::relation_in(schema, name);
    let Some(held) = relation_named(engine, txn, schema, bare)? else {
        return Ok(None);
    };
    let object = match held {
        Relation::Table => Some(format!("{schema}.{bare}")),
        Relation::View | Relation::MaterializedView => {
            ownership::relation_owner_key(engine, txn, name, held)?
        },
        Relation::Sequence | Relation::Index => None,
    };
    match held {
        Relation::Sequence => {
            ownership::require(engine, txn, ast::ObjectKind::Sequence, name, "replace")?;
        },
        // An index belongs to its table's owner; it is never a view, whoever asks.
        Relation::Index => {},
        Relation::Table => {
            ownership::require(
                engine,
                txn,
                ast::ObjectKind::Table,
                &format!("{schema}.{bare}"),
                "replace",
            )?;
        },
        Relation::View | Relation::MaterializedView => {
            ownership::require_view(engine, txn, name, held, "replace")?;
        },
    }
    if held != kind {
        return Err(Error::WrongObjectType(format!(
            "\"{name}\" is not {}",
            kind.with_article()
        )));
    }
    // A view whose owner key is a table's as well reads as the bootstrap superuser's.
    object.map_or_else(
        || Ok(Some(crate::BOOTSTRAP_SUPERUSER.to_owned())),
        |object| crate::rbac::object_owner(engine, txn, ast::ObjectKind::Table, &object).map(Some),
    )
}

/// `CREATE MATERIALIZED VIEW`: run the body once and store its rows in a backing table named
/// after the view, so reads are ordinary table scans, and record its defining SQL so it can be
/// refreshed. `OR REPLACE` replaces an existing materialized view; otherwise a name clash errors.
/// Keep in the catalogs what the materialized view `p`, over the backing table `table_id`, was made
/// with: its definition, the sequences it reads by identity, its schema, search path and bindings,
/// and the relations it reads.
fn record_materialized_view(
    p: &PhysicalMaterializedView,
    table_id: nusadb_core::TableId,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let at = store_view_def_at(engine, txn, MATVIEW_CATALOG, &p.name, &p.definition_sql)?;
    seq_identity::store(
        engine,
        txn,
        MATVIEW_TYPES_CATALOG,
        &p.name,
        &seq_identity::Noted::of(p.functions.identities().to_vec()),
        at,
    )?;
    object_schema::record(engine, txn, object_schema::MATVIEW, &p.name, &p.schema)?;
    store_matview_search_path(engine, txn, &p.name, &p.search_path)?;
    store_matview_types(engine, txn, &p.name, &p.functions)?;
    matview_tables::record(engine, txn, table_id, &p.name, &p.tables, &p.views)
}

fn run_create_materialized_view(
    p: PhysicalMaterializedView,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // IF NOT EXISTS must also no-op on an existing PLAIN view (it has no backing table, so the
    // table lookup below cannot see it) — otherwise the new backing table would silently shadow
    // the view (reads resolve tables before views).
    // The view is filed under its key, `schema.name` outside the default schema, and its backing
    // table is the table of its name in its schema.
    let schema = p.schema.as_str();
    let bare = crate::analyzer::split_key_in(schema, &p.name);
    if schema.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Err(Error::Unsupported(
            "a materialized view in a temporary schema".to_owned(),
        ));
    }
    ambiguous_keys::refuse_dotted_name("materialized view", Some(schema), bare)?;
    if p.if_not_exists && relation_name_held(engine, txn, schema, bare)? {
        crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", p.name));
        return Ok(ExecutionResult::MaterializedViewCreated);
    }
    // `OR REPLACE` replaces a materialized view, keeping its owner and grants. Any other relation of
    // the name stays: it is refused, after the same ownership check a real replacement passes.
    let replaced_owner = if p.or_replace {
        replace_target_owner(&p.name, schema, Relation::MaterializedView, engine, txn)?
    } else {
        None
    };
    // What the body reads stays what it was analyzed over until this transaction ends.
    matview_tables::hold_read(engine, txn, &p.tables, &p.views, &p.view_bodies)?;
    let mut replaced = None;
    match engine.lookup_table_as_of_in(txn, schema, bare)? {
        Some(existing) if p.or_replace => {
            // Checked before anything is replaced, since the body reads the view under the name
            // which is about to be dropped, and against what every committed transaction recorded:
            // the relations the body reads are held, and the view is held from here on.
            engine.lock_table(
                txn,
                existing.id,
                nusadb_core::engine::TableLockMode::AccessExclusive,
            )?;
            {
                let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
                matview_tables::refuse_reading_itself(
                    engine,
                    txn,
                    &p.name,
                    existing.id,
                    &p.tables,
                )?;
            }
            drop_backing_table(&existing, engine, txn)?;
            replaced = Some(existing.id);
        },
        Some(_) if p.if_not_exists => {
            crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", p.name));
            return Ok(ExecutionResult::MaterializedViewCreated);
        },
        Some(_) => return Err(Error::TableExists { name: p.name }),
        None if replaced_owner.is_none() => {
            require_relation_name_free(engine, txn, schema, bare, Relation::MaterializedView)?;
        },
        None => {},
    }
    let def = TableDef {
        schema: schema.to_owned(),
        name: bare.to_owned(),
        columns: p
            .columns
            .iter()
            .map(|(name, ty)| ColumnDef {
                name: name.clone(),
                ty: *ty,
                nullable: true,
            })
            .collect(),
    };
    let table_id = engine.create_table(txn, &def)?;
    // Own the backing table under the creator, like every other table-creating path; a replacement
    // stays with the owner of what it replaced, and keeps its grants. A new one takes no grant left
    // under the name by a relation that is gone.
    let object = format!("{}.{}", def.schema, def.name);
    if replaced_owner.is_none() {
        ownership::require_key_free(engine, txn, ast::ObjectKind::Table, &object)?;
        crate::rbac::forget_grants_left_under(engine, txn, ast::ObjectKind::Table, &object)?;
    }
    crate::rbac::set_owner(
        engine,
        txn,
        crate::ast::ObjectKind::Table,
        &object,
        &replaced_owner.unwrap_or_else(session_ctx::current_user),
    )?;
    // The backing table is new, so the body cannot read it: stream the rows straight in.
    let schema: Vec<ColumnType> = p.columns.iter().map(|(_, ty)| *ty).collect();
    let mut rows = stream::stream_op(&p.body, engine, txn)?;
    while let Some(row) = rows.try_next()? {
        engine.insert(txn, table_id, &row::encode(&row, &schema)?)?;
    }
    record_materialized_view(&p, table_id, engine, txn)?;
    // The functions the body calls are the ones its creation resolved, whatever the search path
    // of a later refresh.
    routine_deps::record_made_matview(engine, txn, &p.name, &p.functions)?;
    // The views created over the one replaced read this one now, as they read it by its name.
    if let Some(old) = replaced {
        let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
        matview_tables::rebind(engine, txn, old, table_id)?;
    }
    // Register for incremental maintenance when the body is IVM-eligible; otherwise the view
    // is full-refresh-only. `OR REPLACE` re-registers (or, for a now-ineligible body, clears any prior
    // registration).
    if let Some(base) = &p.ivm_base {
        ivm::register_ivm_view(engine, txn, &p.name, table_id, base)?;
    } else {
        ivm::unregister_ivm_view(engine, txn, &p.name)?;
    }
    Ok(ExecutionResult::MaterializedViewCreated)
}

/// Whether the table `schema.name` is the backing table of a materialized view.
///
/// # Errors
/// Storage errors.
pub(super) fn is_materialized_view(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<bool, Error> {
    let key = crate::analyzer::qualified_display(schema, name);
    Ok(load_view_def(engine, txn, MATVIEW_CATALOG, &key)?.is_some()
        && matview_parts(engine, txn, &key)?.0 == schema)
}

/// The schema and the name of the type (an enum type, a composite type or a domain) filed under
/// the type key `key` (`schema.name`, bare in the default schema), read as [`matview_parts`] reads
/// a materialized view's.
///
/// # Errors
/// Storage errors.
pub(super) fn type_parts(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<(String, String), Error> {
    object_schema::default_schema_parts(engine, txn, object_schema::TYPE, key)
}

/// The schema and the name of the materialized view filed under the catalog key `key`
/// (`schema.name`, bare in the default schema). A dotted key recorded in a schema is that
/// schema's; any other is the default schema's, whose views an earlier release could name with a
/// dot.
///
/// # Errors
/// Storage errors.
pub(super) fn matview_parts(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<(String, String), Error> {
    object_schema::default_schema_parts(engine, txn, object_schema::MATVIEW, key)
}

/// The owner catalog's key of the materialized view filed under `key`: its backing table's,
/// `schema.name`.
///
/// # Errors
/// Storage errors.
pub(super) fn matview_owner_key(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<String, Error> {
    let (schema, name) = matview_parts(engine, txn, key)?;
    Ok(format!("{schema}.{name}"))
}

/// The backing table of the materialized view filed under `key`, as `txn` sees it.
///
/// # Errors
/// Storage errors.
pub(super) fn matview_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<Option<TableSchema>, Error> {
    let (schema, name) = matview_parts(engine, txn, key)?;
    Ok(engine.lookup_table_as_of_in(txn, &schema, &name)?)
}

/// Move what the materialized view filed under the key `old` of `schema`, whose backing table
/// `table` was just renamed, keeps under its key to the key `new`: its definition, the
/// `search_path` of its body, its incremental maintenance, its comment, the record of the
/// functions it calls, and the record of what it reads.
/// Its `REFRESH` then works under the new name, and the record still names the view as the
/// database opens.
///
/// # Errors
/// Storage errors.
pub(super) fn rename_materialized_view(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: nusadb_core::TableId,
    old: &str,
    new: &str,
    schema: &str,
) -> Result<(), Error> {
    object_schema::forget(engine, txn, object_schema::MATVIEW, old)?;
    object_schema::record(engine, txn, object_schema::MATVIEW, new, schema)?;
    let old_at = view_def_tid(engine, txn, MATVIEW_CATALOG, old)?;
    for catalog in [MATVIEW_CATALOG, MATVIEW_PATH_CATALOG, MATVIEW_TYPES_CATALOG] {
        if let Some(def) = load_view_def(engine, txn, catalog, old)? {
            delete_view_def(engine, txn, catalog, old)?;
            store_view_def(engine, txn, catalog, new, &def)?;
        }
    }
    // The sequences it names by identity follow its definition to its new row.
    let new_at = view_def_tid(engine, txn, MATVIEW_CATALOG, new)?;
    seq_identity::rename(
        engine,
        txn,
        MATVIEW_TYPES_CATALOG,
        (old, old_at),
        (new, new_at),
    )?;
    if let Some(view) = ivm::registration_of(engine, txn, old)? {
        ivm::unregister_ivm_view(engine, txn, old)?;
        ivm::register_ivm_view(engine, txn, new, table, &view.base)?;
    }
    comment::rename_matview(
        engine,
        txn,
        schema,
        crate::analyzer::split_key_in(schema, old),
        crate::analyzer::split_key_in(schema, new),
    )?;
    routine_deps::rename_matview(engine, txn, old, new)?;
    matview_tables::rename(engine, txn, table, new)
}

/// Engine-scoped catalog of the `search_path` each materialized view's body was resolved through,
/// when it was not the default one: `(view name, schemas joined by commas)`, in the shape of
/// [`MATVIEW_CATALOG`]. A view with no row resolves through the default schema.
const MATVIEW_PATH_CATALOG: &str = "nusadb_matview_search_paths";

/// Record the `search_path` materialized view `name` was created under, or forget it when it is
/// the default one.
fn store_matview_search_path(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    search_path: &[String],
) -> Result<(), Error> {
    let schemas: Vec<&str> = search_path
        .iter()
        .map(String::as_str)
        .filter(|schema| !temp_schemas::is_temporary(engine, schema))
        .collect();
    if schemas.is_empty() || schemas == [nusadb_core::PUBLIC_SCHEMA] {
        delete_view_def(engine, txn, MATVIEW_PATH_CATALOG, name)?;
        return Ok(());
    }
    // A schema name may hold a comma; quote each one as an identifier.
    let joined = schemas
        .iter()
        .map(|schema| format!("\"{}\"", schema.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(",");
    store_view_def(engine, txn, MATVIEW_PATH_CATALOG, name, &joined)
}

/// Engine-scoped catalog of the user-defined types outside the default schema, and the sequences,
/// each materialized view's body names by an unqualified name: per view name, those bindings as
/// [`NameBindings::encode`](crate::analyzer::NameBindings::encode) writes them. A view with no row
/// names only default-schema types and no sequence that way.
const MATVIEW_TYPES_CATALOG: &str = "nusadb_matview_type_bindings";

/// Record the type and sequence bindings of `bindings` for materialized view `name`, or forget
/// them when there are none.
pub(super) fn store_matview_types(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    bindings: &crate::analyzer::NameBindings,
) -> Result<(), Error> {
    if bindings.binds_types() {
        object_schema::mark_schema_type_names(engine, txn)?;
    }
    if bindings.binds_types() || !bindings.sequences().is_empty() {
        store_view_def(
            engine,
            txn,
            MATVIEW_TYPES_CATALOG,
            name,
            &bindings.types_and_sequences().encode(),
        )
    } else {
        delete_view_def(engine, txn, MATVIEW_TYPES_CATALOG, name).map(drop)
    }
}

/// The type bindings materialized view `name` was created with (none for a view whose body names
/// only default-schema types, or one an earlier release made).
pub(super) fn matview_types(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<crate::analyzer::NameBindings, Error> {
    Ok(load_view_def(engine, txn, MATVIEW_TYPES_CATALOG, name)?
        .and_then(|encoded| crate::analyzer::NameBindings::decode(&encoded))
        .unwrap_or_default())
}

/// The type bindings materialized view `name` was created with ([`matview_types`]), with the
/// sequences it names by identity when it has a note written for its definition's row.
pub(super) fn matview_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<crate::analyzer::NameBindings, Error> {
    let types = matview_types(engine, txn, name)?;
    Ok(match matview_noted(engine, txn, name)? {
        Some(noted) => types.with_identities(noted.identities),
        None => types,
    })
}

/// [`matview_names`] for every materialized view at once, by key, in one pass over the catalog of
/// materialized views and one over the catalog of their bindings and notes.
///
/// # Errors
/// Storage errors.
pub(super) fn matview_names_of_all(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<std::collections::HashMap<String, crate::analyzer::NameBindings>, Error> {
    let mut out = std::collections::HashMap::new();
    let Some(views) = engine.lookup_table_as_of(txn, MATVIEW_CATALOG)? else {
        return Ok(out);
    };
    // Where each one's definition row is.
    let mut rows = std::collections::HashMap::new();
    let mut scan = engine.scan(txn, views.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let [ast::Value::Text(name), _] = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?.as_slice() {
            rows.insert(name.clone(), tid);
        }
    }
    drop(scan);
    let (mut types, mut notes) = (
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
    );
    if let Some(records) = engine.lookup_table_as_of(txn, MATVIEW_TYPES_CATALOG)? {
        let mut scan = engine.scan(txn, records.id)?;
        while let Some((_, bytes)) = scan.try_next()? {
            if let [ast::Value::Text(name), ast::Value::Text(text)] =
                row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?.as_slice()
            {
                if let Some(view) = seq_identity::noted_key(name) {
                    notes.entry(view.to_owned()).or_insert_with(|| text.clone());
                } else {
                    types.entry(name.clone()).or_insert_with(|| text.clone());
                }
            }
        }
    }
    for (name, at) in rows {
        let bindings = types
            .get(&name)
            .and_then(|encoded| crate::analyzer::NameBindings::decode(encoded))
            .unwrap_or_default();
        let bindings = match notes
            .get(&name)
            .and_then(|text| seq_identity::read(text, Some(at)))
        {
            Some(noted) => bindings.with_identities(noted.identities),
            None => bindings,
        };
        out.insert(name, bindings);
    }
    Ok(out)
}

/// What materialized view `name` notes of the sequences it names, when it has a note written for
/// its definition's row.
fn matview_noted(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<seq_identity::Noted>, Error> {
    let at = view_def_tid(engine, txn, MATVIEW_CATALOG, name)?;
    seq_identity::load(engine, txn, MATVIEW_TYPES_CATALOG, name, at)
}

/// The `search_path` materialized view `name` was created under.
pub(super) fn matview_search_path(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Vec<String>, Error> {
    Ok(
        load_view_def(engine, txn, MATVIEW_PATH_CATALOG, name)?.map_or_else(
            || vec![nusadb_core::PUBLIC_SCHEMA.to_owned()],
            |joined| crate::search_path_schemas(Some(&joined)),
        ),
    )
}

/// `DROP DATABASE name [FORCE]` (or the `FIX DROP DATABASE name` alias): drop every user table in the
/// single database (NusaDB is one database per data directory).
///
/// **Parity guard:** this only wipes when `name` matches the current database
/// ([`session_ctx::current_database`]); dropping any *other* name is an accepted no-op, exactly as
/// `DROP DATABASE other` against a multi-database server leaves the connected database's tables
/// untouched. So a portable script that brackets work with `CREATE DATABASE x; … ; DROP DATABASE x`
/// never wipes the real data.
///
/// Unless `force` (the `FORCE` keyword / `FIX` alias), each table is **backed up** first — its current columns and all of
/// its rows (a data safety net, not a full-fidelity clone: constraints and secondary indexes are not
/// copied) — into a fresh table `{name}_{datetime}_{table}`, so an accidental `DROP DATABASE` is
/// recoverable. Rows are read through [`scan::scan_table`], which already transforms each stored row to
/// the table's current schema, then re-encoded for the backup — so a table with `ALTER TABLE` history
/// backs up correctly.
///
/// System catalog tables (the [`SYSTEM_TABLE_PREFIX`](crate::analyzer::SYSTEM_TABLE_PREFIX)) are never
/// touched. The table list is snapshotted before any backup is created, so a backup is never itself
/// backed up or dropped. Everything runs in the caller's transaction, so any failure rolls the whole
/// operation back — there is no half-dropped database.
///
/// # Errors
/// Propagates engine list / lookup / create / scan / insert / drop errors.
fn run_drop_database(
    plan: &crate::planner::DropDatabasePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // Parity guard: NusaDB serves a single database, so only dropping *that* database — by its current
    // name — wipes its tables. Dropping any other name is an accepted no-op, exactly as
    // `DROP DATABASE other` against a multi-database server leaves the connected database's tables
    // untouched. This keeps a portable script that brackets work with
    // `CREATE DATABASE x; … ; DROP DATABASE x` (a common ecosystem / differential-test idiom) from
    // wiping the real data.
    if !plan
        .name
        .eq_ignore_ascii_case(&session_ctx::current_database())
    {
        return Ok(ExecutionResult::DatabaseDropped);
    }

    // The user tables to drop, enumerated under THIS transaction's snapshot (not the
    // non-transactional `list_tables`, whose latest-committed view races a just-committed prior
    // statement on a reused connection → an empty list → a silent no-op). Snapshotted before any
    // backup table is created so backups are never themselves backed up or re-dropped. System catalog
    // tables are excluded.
    let originals: Vec<String> = engine
        .list_tables_as_of(txn)?
        .into_iter()
        .filter(|name| !name.starts_with(crate::analyzer::SYSTEM_TABLE_PREFIX))
        .collect();

    if !plan.force {
        let stamp = crate::temporal::compact_stamp(clock::statement_now_micros());
        for name in &originals {
            let Some(schema) = engine.lookup_table_as_of(txn, name)? else {
                continue; // vanished concurrently — nothing to back up
            };
            // The backup carries the original's current columns; rows come from `scan_table` already
            // normalised to that schema, then re-encoded, so the copy is faithful even after ALTERs.
            let backup = TableDef {
                schema: "public".to_owned(),
                name: format!("{}_{}_{}", plan.name, stamp, name),
                columns: schema.columns.clone(),
            };
            let col_types: Vec<ColumnType> = schema.columns.iter().map(|c| c.ty).collect();
            let rows = scan::scan_table(&schema, engine, txn)?;
            let backup_id = engine.create_table(txn, &backup)?;
            for (_tid, values) in rows {
                engine.insert(txn, backup_id, &row::encode(&values, &col_types)?)?;
            }
        }
    }

    // Drop the originals (never the freshly-created backups — they are not in `originals`).
    for name in &originals {
        if let Some(schema) = engine.lookup_table_as_of(txn, name)? {
            index_defs::forget_table(engine, txn, schema.id)?;
            engine.drop_table(txn, schema.id)?;
        }
    }
    Ok(ExecutionResult::DatabaseDropped)
}

/// The synthetic check, as `(name, predicate)`, that holds a `SMALLINT` or `INTEGER` column named
/// `column` to the range of its width (`nusadb_typeck_<column>`, the check `CREATE TABLE` gives a
/// column it declares of that type), or `None` for any other type.
pub(super) fn int_width_check(column: &str, ty: ColumnType) -> Option<(String, String)> {
    let (lo, hi) = match ty {
        ColumnType::SmallInt => (i64::from(i16::MIN), i64::from(i16::MAX)),
        ColumnType::Int => (i64::from(i32::MIN), i64::from(i32::MAX)),
        _ => return None,
    };
    Some((
        format!("{}{column}", crate::SYNTHETIC_TYPE_CHECK_PREFIX),
        format!("\"{}\" BETWEEN {lo} AND {hi}", column.replace('"', "\"\"")),
    ))
}

/// `CREATE TABLE [IF NOT EXISTS] name [(cols)] AS <select>`: create a fresh table from the
/// query's derived schema and seed it with the query's rows. Unlike a materialized view, the result
/// is an independent table — no recorded definition, no incremental maintenance. With `IF NOT EXISTS`
/// an already-existing table makes the statement a no-op (the query is not run again).
fn run_create_table_as(
    p: &PhysicalCreateTableAs,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    if let Some(existing) = engine.lookup_table_as_of_in(txn, &p.schema, &p.name)? {
        if p.if_not_exists {
            crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", p.name));
            return Ok(ExecutionResult::Created(existing.id));
        }
        // The analyzer already rejected a name clash without IF NOT EXISTS; guard defensively in case
        // the table was created concurrently after analysis.
        return Err(Error::TableExists {
            name: crate::analyzer::qualified_display(&p.schema, &p.name),
        });
    }
    if p.if_not_exists && relation_name_held(engine, txn, &p.schema, &p.name)? {
        crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", p.name));
        return Ok(ExecutionResult::Created(nusadb_core::TableId(0)));
    }
    require_relation_name_free(engine, txn, &p.schema, &p.name, Relation::Table)?;
    let def = TableDef {
        schema: p.schema.clone(),
        name: p.name.clone(),
        columns: p
            .columns
            .iter()
            .map(|(name, ty)| ColumnDef {
                name: name.clone(),
                ty: *ty,
                nullable: true,
            })
            .collect(),
    };
    let table_id = engine.create_table(txn, &def)?;
    // A `SMALLINT` or `INTEGER` column takes the range check of its width, as one `CREATE TABLE`
    // declares does, so a later write past the range is refused as there.
    for column in &def.columns {
        if let Some((name, predicate)) = int_width_check(&column.name, column.ty) {
            engine.add_check_constraint(txn, table_id, &name, predicate.as_bytes())?;
        }
    }
    // Record the creator as owner, exactly as `run_create_table` does — without it a CTAS table
    // falls back to the bootstrap-superuser default and its own creator cannot read it. Like it,
    // the table takes no grant left under its name.
    let object = format!("{}.{}", def.schema, def.name);
    ownership::require_key_free(engine, txn, ast::ObjectKind::Table, &object)?;
    crate::rbac::forget_grants_left_under(engine, txn, ast::ObjectKind::Table, &object)?;
    crate::rbac::set_owner(
        engine,
        txn,
        crate::ast::ObjectKind::Table,
        &object,
        &session_ctx::current_user(),
    )?;
    // Stream the source rows straight into the new table: the body never reads the new (empty)
    // table, so inserting as the rows arrive is the same as inserting them all at the end.
    let schema: Vec<ColumnType> = p.columns.iter().map(|(_, ty)| *ty).collect();
    let mut rows = stream::stream_op(&p.body, engine, txn)?;
    while let Some(row) = rows.try_next()? {
        engine.insert(txn, table_id, &row::encode(&row, &schema)?)?;
    }
    Ok(ExecutionResult::Created(table_id))
}

/// `CREATE [OR REPLACE] VIEW name AS <select>` (non-materialized): record the defining SQL in the
/// view catalog so reads can inline it; no backing table is created. `OR REPLACE` overwrites an
/// existing view; otherwise the analyzer has already rejected a name clash.
fn run_create_view(
    p: &CreatePlainViewPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // IF NOT EXISTS: re-checked here as last committed (the analyzer skipped its clash error): an
    // existing relation of the name makes this a no-op.
    let (schema, bare) = ownership::relation_in(&p.schema, &p.name);
    // A replacement is made in the schema too, so it holds the schema as a new view does.
    claim_schema(engine, txn, schema)?;
    if p.if_not_exists && relation_name_held(engine, txn, schema, bare)? {
        crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", p.name));
        return Ok(ExecutionResult::ViewCreated);
    }
    if p.or_replace {
        // A materialized view being created over the view holds it shared.
        lock_view(
            engine,
            txn,
            &p.name,
            nusadb_core::engine::RowLockMode::Exclusive,
        )?;
    }
    if !p.or_replace
        || replace_target_owner(&p.name, schema, Relation::View, engine, txn)?.is_none()
    {
        ambiguous_keys::refuse_dotted_name("view", Some(schema), bare)?;
        require_relation_name_free(engine, txn, schema, bare, Relation::View)?;
        ownership::record(
            engine,
            txn,
            ast::ObjectKind::Table,
            &ownership::view_object(&p.name),
        )?;
    }
    let definition_at = store_view_def_at(engine, txn, VIEW_CATALOG, &p.name, &p.definition_sql)?;
    // Which schema the key is in, for a key the name alone cannot say it of.
    object_schema::record(engine, txn, object_schema::VIEW, &p.name, &p.schema)?;
    // Record (or, under OR REPLACE, clear) the explicit column-name list. Always remove the prior
    // entry first so replacing a `VIEW v(a,b)` with a plain `VIEW v` drops the stale rename.
    if p.columns.is_empty() {
        delete_view_def(engine, txn, VIEW_COLUMNS_CATALOG, &p.name)?;
    } else {
        let joined = p.columns.join(&VIEW_COLUMN_SEP.to_string());
        store_view_def(engine, txn, VIEW_COLUMNS_CATALOG, &p.name, &joined)?;
    }
    // Record (or, under OR REPLACE, clear) the `WITH CHECK OPTION` flag — always clear the prior
    // entry first so replacing a checked view with an unchecked one drops the stale flag.
    if p.check_option {
        store_view_def(engine, txn, VIEW_CHECK_CATALOG, &p.name, "cascaded")?;
    } else {
        delete_view_def(engine, txn, VIEW_CHECK_CATALOG, &p.name)?;
    }
    // Record (or, under OR REPLACE, clear) whether the body reads as the view's owner: a
    // replacement takes the options it is written with, as a new view does.
    if p.security_invoker {
        delete_view_def(engine, txn, VIEW_SECURITY_CATALOG, &p.name)?;
    } else {
        store_view_def(engine, txn, VIEW_SECURITY_CATALOG, &p.name, RUNS_AS_OWNER)?;
    }
    // Record what the body's names were bound to, so it reads the same relations whoever reads it.
    store_view_bindings(engine, txn, &p.name, &p.bindings, definition_at)?;
    hold_what_a_view_reads(engine, txn, &p.name)?;
    Ok(ExecutionResult::ViewCreated)
}

/// `ALTER VIEW ... SET | RESET (security_invoker)`: switch whose rights the view reads its
/// relations with. Only the view's owner (or a superuser) may.
fn run_alter_view_security(
    p: &crate::planner::AlterViewSecurityPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let Some(key) = &p.key else {
        crate::notice::skipped_missing(&format!("relation \"{}\"", p.written));
        return Ok(ExecutionResult::ViewAltered);
    };
    lock_view(
        engine,
        txn,
        key,
        nusadb_core::engine::RowLockMode::Exclusive,
    )?;
    {
        let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
        if load_view_def(engine, txn, VIEW_CATALOG, key)?.is_none() {
            return Err(Error::TableNotFound { name: key.clone() });
        }
    }
    ownership::require_view(engine, txn, key, Relation::View, "alter")?;
    if p.security_invoker {
        delete_view_def(engine, txn, VIEW_SECURITY_CATALOG, key)?;
    } else {
        store_view_def(engine, txn, VIEW_SECURITY_CATALOG, key, RUNS_AS_OWNER)?;
    }
    Ok(ExecutionResult::ViewAltered)
}

/// Hold the relations plain view `key`'s body reads until the creating transaction ends: each table
/// shared, each view by its shared view lock. A `DROP` of one of them holds it exclusively before
/// it looks for the views that read it, so of the two, the one that comes second fails with `40001`
/// and a view is never left reading a relation dropped beside its creation. A relation dropped by a
/// transaction that committed before the lock was taken is gone when read again, which is `40001`
/// too.
///
/// # Errors
/// `40001` as above; storage errors.
fn hold_what_a_view_reads(engine: &dyn StorageEngine, txn: TxnId, key: &str) -> Result<(), Error> {
    let Some(reads) = column_deps::reads_of_view(engine, txn, key)? else {
        return Ok(());
    };
    // The catalog views of `information_schema` and the like have no table of their own to hold.
    let mut tables = Vec::with_capacity(reads.tables.len());
    for id in &reads.tables {
        if engine.lookup_table_by_id_as_of(txn, *id)?.is_some() {
            tables.push(*id);
        }
    }
    for id in &tables {
        engine.lock_table(txn, *id, nusadb_core::engine::TableLockMode::AccessShare)?;
    }
    for view in &reads.views {
        lock_view(engine, txn, view, nusadb_core::engine::RowLockMode::Shared)?;
    }
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    for id in &tables {
        if engine.lookup_table_by_id_as_of(txn, *id)?.is_none() {
            return Err(nusadb_core::Error::SerializationConflict { txn }.into());
        }
    }
    for view in &reads.views {
        if load_view_def(engine, txn, VIEW_CATALOG, view)?.is_none() {
            return Err(nusadb_core::Error::SerializationConflict { txn }.into());
        }
    }
    Ok(())
}

/// Record what the unqualified names of plain view `name` were bound to, with the place of the
/// definition row it was made with (`at`). Every view made from now on has a record, which tells
/// it from one an earlier release made.
fn store_view_bindings(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    bindings: &crate::analyzer::NameBindings,
    at: nusadb_core::engine::Tid,
) -> Result<(), Error> {
    if bindings.binds_types() {
        object_schema::mark_schema_type_names(engine, txn)?;
    }
    let record = format!("{BINDING_RECORD}{}\u{0}{}", tid_text(at), bindings.encode());
    // The record and its note are kept in the same catalog: the rows of both go in one pass.
    let note = seq_identity::note_key(name);
    let rows = view_def_rows_named(engine, txn, VIEW_PATH_CATALOG, name, &[name, &note])?;
    delete_catalog_rows(engine, txn, &rows)?;
    insert_view_def(engine, txn, VIEW_PATH_CATALOG, name, &record)?;
    seq_identity::store_new(
        engine,
        txn,
        VIEW_PATH_CATALOG,
        name,
        &seq_identity::Noted::of(bindings.identities().to_vec()),
        at,
    )
}

/// The mark a view's binding record starts with, which no search-path record of an unreleased
/// build started with.
const BINDING_RECORD: char = '\u{1}';

/// A view binding record's parts: the place of the definition row it was made with, and the
/// bindings; `None` for a record of another form.
fn split_binding_record(record: &str) -> Option<(&str, crate::analyzer::NameBindings)> {
    let (made_at, encoded) = record.strip_prefix(BINDING_RECORD)?.split_once('\u{0}')?;
    Some((made_at, crate::analyzer::NameBindings::decode(encoded)?))
}

/// `REFRESH MATERIALIZED VIEW name`: re-execute the view's stored definition and replace its
/// backing rows in place. A name that is not a materialized view gets one of two answers: `42809`
/// if it names something else (a table or a plain view), `42P01` if it names nothing.
fn run_refresh_materialized_view(
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let Some(def_sql) = load_view_def(engine, txn, MATVIEW_CATALOG, name)? else {
        // Two different mistakes shared one message here. A name that is nothing at all is
        // `42P01`; a name that exists but is a plain table or a plain view is `42809`, which tells
        // the caller the name is right and the statement is the wrong one to use on it.
        //
        // A plain view has to be asked for separately: `run_create_view` stores a definition and
        // creates no backing table, so a table lookup alone reports a view as "not found" — true of
        // no table and false of the view the caller can see.
        let (schema, bare) = ownership::relation_of(name);
        let names_something = engine.lookup_table_as_of_in(txn, schema, bare)?.is_some()
            || load_view_def(engine, txn, VIEW_CATALOG, name)?.is_some();
        return Err(if names_something {
            Error::WrongObjectType(format!(
                "`{name}` is not a materialized view (no stored definition to refresh)"
            ))
        } else {
            Error::TableNotFound {
                name: name.to_owned(),
            }
        });
    };
    let table = matview_table(engine, txn, name)?.ok_or_else(|| Error::TableNotFound {
        name: name.to_owned(),
    })?;
    ownership::require_relation(engine, txn, &table.schema, &table.name, "refresh")?;
    let owner = crate::rbac::object_owner(
        engine,
        txn,
        ast::ObjectKind::Table,
        &format!("{}.{}", table.schema, table.name),
    )?;
    let registration = ivm::registration_of(engine, txn, name)?;
    // The relations the body was created over; for an incrementally maintained view no such record
    // was made for, the table it follows. A view an earlier release made is recorded as the
    // database opens, and is not refreshed by name before that.
    let bound = match matview_tables::load(engine, txn, table.id)? {
        Some(bound) => bound,
        None => match &registration {
            Some(view) => matview_tables::Bindings {
                tables: vec![view.base.bound()],
                ..matview_tables::Bindings::default()
            },
            None => {
                return Err(Error::Coded {
                    message: format!(
                        "materialized view \"{name}\" was created by an earlier release, which did \
                         not record the relations its body reads, and they have not been recorded \
                         since; they are recorded as the database opens, or drop the view and \
                         create it again"
                    ),
                    sqlstate: "55000",
                });
            },
        },
    };
    matview_tables::require_present(engine, txn, name, table.id, &bound)?;
    let path = matview_search_path(engine, txn, name)?;
    // Re-analyze, re-plan and run the stored SELECT on behalf of the view's owner (`CURRENT_USER`
    // and the policies of a table it reads are the owner's), never through a temporary table of
    // the session refreshing it.
    // The functions the body calls are the ones recorded when it was made.
    let functions = routine_deps::recorded_names(
        engine,
        txn,
        routine_deps::Kind::MaterializedView,
        "",
        "",
        name,
    )?
    .with_types_of(&matview_names(engine, txn, name)?);
    let answerer = matview_answerer(&table.schema, &table.name, path.clone());
    let count = session_ctx::acting_as(&owner, || {
        let catalog = ExecCatalog::for_stored_definition(engine, txn, owner.clone(), path)
            .reading(bound)
            .binding(functions);
        let (logical, resolved) = crate::analyzer::resolving_tables(|| {
            crate::analyzer::reading_stored_text(true, || {
                crate::analyzer::answering_for_sequences(answerer, || {
                    crate::analyze(crate::parse(&def_sql)?, &catalog)
                })
            })
        });
        crate::analyzer::refuse_temporary_in_materialized_view(
            &resolved.tables,
            session_ctx::current_temp_schema().as_deref(),
        )?;
        refresh_rows(logical?, &table, engine, txn)
    })?;
    // An incrementally maintained view keeps being maintained only while that still holds.
    if let Some(view) = registration {
        ivm::keep_or_stop(engine, txn, &view, &def_sql)?;
    }
    Ok(ExecutionResult::MaterializedViewRefreshed(count))
}

/// What answers for a sequence the body of the materialized view `name` of `schema` names by a name
/// its record does not bind (one that did not exist when the view was made) or by a value it
/// computes: the view, whose owner the sequence is checked against, with `path`, the search path it
/// was made under, where such a name is looked up (see
/// [`crate::analyzer::answering_for_sequences`]). A sequence its owner, a superuser or the role
/// refreshing it does not own is refused (`42501`), as for a view.
pub(super) fn matview_answerer(
    schema: &str,
    name: &str,
    path: Vec<String>,
) -> std::sync::Arc<crate::analyzer::RoutineNames> {
    std::sync::Arc::new(crate::analyzer::RoutineNames {
        of: Some(crate::analyzer::RoutineOf::MaterializedView {
            schema: schema.to_owned(),
            name: name.to_owned(),
        }),
        path,
        ..crate::analyzer::RoutineNames::default()
    })
}

/// Replace the rows of materialized view `table` with what its analyzed body `logical` returns,
/// and return how many there are.
fn refresh_rows(
    logical: crate::planner::LogicalPlan,
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<usize, Error> {
    let PhysicalPlan::Select(op, _) = crate::plan(logical) else {
        return Err(Error::Internal(
            "materialized view definition is not a SELECT".to_owned(),
        ));
    };
    let schema = column_types(table);
    // The new rows are complete before any old one is deleted: the query may read the view's own
    // table. With spill configured they wait in a spill file rather than in memory.
    let mut source = stream::stream_op(&op, engine, txn)?;
    let mut count = 0usize;
    if let Some(cfg) = spill::spill_config() {
        let seq = REFRESH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = cfg.dir.join(format!(
            "nusadb-spill-refresh-{}-{seq}.tmp",
            std::process::id()
        ));
        let mut writer = spill::SpillWriter::create(path)?;
        while let Some(row) = source.try_next()? {
            writer.write_row(&row)?;
            count += 1;
        }
        drop(source);
        let mut reader = writer.into_reader()?;
        replace_rows(engine, txn, table.id, &schema, &mut || reader.read_row())?;
    } else {
        let mut rows = Vec::new();
        while let Some(row) = source.try_next()? {
            rows.push(row);
        }
        drop(source);
        ops::enforce_work_mem(&rows)?;
        count = rows.len();
        let mut rows = rows.into_iter();
        replace_rows(engine, txn, table.id, &schema, &mut || Ok(rows.next()))?;
    }
    Ok(count)
}

/// Whether the session may drop what the name in `p` holds: a view for `DROP VIEW`, a materialized
/// view for `DROP MATERIALIZED VIEW`, which it owns. A relation of another kind is `42809`, whoever
/// asks.
///
/// Only the statement a session wrote is checked. A `CASCADE` from a table or a schema drops the
/// dependent views through [`run_drop_view`] on that owner's authority, whoever owns them.
fn check_drop_view(
    p: &DropViewPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<ViewFound>, Error> {
    let (schema, name) = p.schema.as_ref().map_or_else(
        || ownership::relation_of(&p.name),
        |schema| ownership::relation_in(schema, &p.name),
    );
    let wanted = if p.materialized == Some(true) {
        Relation::MaterializedView
    } else {
        Relation::View
    };
    // A name of the default schema without a dot is looked up under its own key, the key the drop
    // reads too: what is found here is kept for it ([`ViewFound`]), in the order
    // [`relation_named`] looks.
    let found = if p.name.contains('.') || schema != nusadb_core::PUBLIC_SCHEMA {
        None
    } else {
        let matview = load_view_def(engine, txn, MATVIEW_CATALOG, &p.name)?.is_some();
        let view_rows = if matview {
            CatalogRows::default()
        } else {
            view_def_rows(engine, txn, VIEW_CATALOG, &p.name)?
        };
        Some(ViewFound { matview, view_rows })
    };
    let held = match &found {
        Some(found) if found.matview => Some(Relation::MaterializedView),
        Some(found) if !found.view_rows.tids.is_empty() => Some(Relation::View),
        _ => relation_named(engine, txn, schema, name)?,
    };
    match held {
        None => Ok(found),
        Some(held) if held == wanted => {
            ownership::require_view(engine, txn, &p.name, held, "drop")?;
            Ok(found)
        },
        Some(_) => Err(Error::WrongObjectType(format!(
            "\"{}\" is not {}",
            p.name,
            wanted.with_article()
        ))),
    }
}

/// What the check of a `DROP VIEW` found under a name of the default schema: whether a
/// materialized view is recorded under it, and the rows of the view catalog that hold a view of
/// the name. The drop that follows in the same statement reads them from here rather than again.
#[derive(Debug)]
struct ViewFound {
    matview: bool,
    view_rows: CatalogRows,
}

/// Refuse to drop `what` while a materialized view reads `relation`, as recorded when the view was
/// created (or, for one an earlier release made, as the database opened); with `cascade`, drop
/// those views first, and every view that reads one of them in turn. Another relation of the name
/// could otherwise be created and read by the next `REFRESH` in its place.
///
/// The views to drop are all found before the first is dropped, each once (see
/// [`matview_tables::dependents_closure`]), and each is then dropped without looking for its own
/// readers again: a long chain of views is dropped without nesting, and views that read one
/// another are each dropped once. Each view found is held exclusively before its own readers are
/// read, as the caller holds the relation it names, and the readers are read as of the moment it
/// is held: a creation over the view holds it shared until it commits, so the two never both
/// commit, and one committed already is read and dropped too. Another drop that holds a view
/// already refuses this one with `40001`.
///
/// # Errors
/// `2BP01` naming the views without `cascade`; `40001` when another transaction holds one of the
/// views; what dropping them fails with.
fn drop_dependent_materialized_views(
    engine: &dyn StorageEngine,
    txn: TxnId,
    relation: matview_tables::Read<'_>,
    what: &str,
    cascade: bool,
) -> Result<(), Error> {
    // The caller holds the relation exclusively, and a creation of a materialized view over it
    // holds it shared: one that committed since this transaction's snapshot is read too.
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    let dependents = if cascade {
        matview_tables::dependents_closure(engine, txn, relation, &mut |view| {
            engine.lock_table(
                txn,
                view.table,
                nusadb_core::engine::TableLockMode::AccessExclusive,
            )?;
            refuse_if_dropped_since_read(
                engine,
                txn,
                nusadb_core::PUBLIC_SCHEMA,
                &view.name,
                view.table,
            )?;
            // The fresh view above was taken before this view was held: a creation over it that
            // committed in between is missing from it. Now that nothing can commit over the view,
            // read on from this moment.
            drop(crate::rbac::LatestReads::begin(engine, txn)?);
            Ok(())
        })?
    } else {
        matview_tables::dependents(engine, txn, relation)?
    };
    if dependents.is_empty() {
        return Ok(());
    }
    if !cascade {
        let names = dependents
            .iter()
            .map(|dependent| format!("\"{}\"", dependent.name))
            .collect::<Vec<_>>()
            .join(", ");
        let readers = if dependents.len() == 1 {
            format!("materialized view {names} reads it")
        } else {
            format!("materialized views {names} read it")
        };
        return Err(Error::DependentObjects(format!(
            "cannot drop {what} because other objects depend on it: {readers}; use DROP ... \
             CASCADE to drop them too"
        )));
    }
    // Every view is held by now, so nothing refuses the drops below for a conflict: the notices
    // name what is dropped.
    for dependent in &dependents {
        crate::notice::notice(format!(
            "drop cascades to materialized view \"{}\"",
            dependent.name
        ));
    }
    for dependent in dependents {
        drop_view(
            &DropViewPlan {
                name: dependent.name,
                schema: None,
                if_exists: true,
                materialized: Some(true),
                cascade: true,
            },
            engine,
            txn,
            Readers::Dropped,
            None,
        )?;
    }
    Ok(())
}

/// Refuse to drop `what` while a plain view, or a materialized view through one, reads `dropped`
/// (see [`column_deps::relation_dependents`]); with `cascade`, drop every such view, and every view
/// that reads one of them in turn. A view left behind would fail on every read, and would read
/// another relation made under the name later.
///
/// The dependents are read as last committed, after the caller has taken the relation
/// exclusively. Each one found is then held exclusively too: a view being created over it holds
/// it shared until it commits (as a view being created over the dropped relation holds that), so
/// the two never both commit.
///
/// # Errors
/// `2BP01` naming the views without `cascade`; `40001` when another transaction holds one of them;
/// what dropping them fails with.
fn drop_dependent_views(
    engine: &dyn StorageEngine,
    txn: TxnId,
    dropped: column_deps::Dropped<'_>,
    what: &str,
    cascade: bool,
) -> Result<(), Error> {
    let dependents = {
        let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
        column_deps::relation_dependents(engine, txn, dropped)?
    };
    if dependents.is_empty() {
        return Ok(());
    }
    if !cascade {
        let names = dependents
            .iter()
            .map(|d| format!("{} \"{}\"", d.kind, d.key))
            .collect::<Vec<_>>()
            .join(", ");
        let verb = if dependents.len() == 1 {
            "reads"
        } else {
            "read"
        };
        return Err(Error::DependentObjects(format!(
            "cannot drop {what} because other objects depend on it: {names} {verb} it; use \
             DROP ... CASCADE to drop them too"
        )));
    }
    for dependent in &dependents {
        if dependent.kind == "view" {
            lock_view(
                engine,
                txn,
                &dependent.key,
                nusadb_core::engine::RowLockMode::Exclusive,
            )?;
        } else if let Some(table) = engine.lookup_table_as_of(txn, &dependent.key)? {
            engine.lock_table(
                txn,
                table.id,
                nusadb_core::engine::TableLockMode::AccessExclusive,
            )?;
        }
    }
    for dependent in &dependents {
        crate::notice::notice(format!(
            "drop cascades to {} \"{}\"",
            dependent.kind, dependent.key
        ));
    }
    // The views that read others come last in the list and go first.
    for dependent in dependents.into_iter().rev() {
        drop_view(
            &DropViewPlan {
                materialized: Some(dependent.kind != "view"),
                name: dependent.key,
                schema: None,
                if_exists: true,
                cascade: true,
            },
            engine,
            txn,
            Readers::Dropped,
            None,
        )?;
    }
    Ok(())
}

/// Refuse with a serialization failure (`40001`) when table `schema.name`, which this statement read
/// at its snapshot as table `id` and has just been granted its lock on, is no longer that table: a
/// transaction that committed before the lock was granted dropped it (and maybe made another of
/// the name). The statement would otherwise go on dropping a table that is gone; run again, it
/// finds what is there now, as a statement starting after that drop does.
pub(super) fn refuse_if_dropped_since_read(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
    id: nusadb_core::TableId,
) -> Result<(), Error> {
    match engine.lookup_table_in(schema, name)? {
        Some(table) if table.id == id => Ok(()),
        _ => Err(nusadb_core::Error::SerializationConflict { txn }.into()),
    }
}

/// Whether a view's drop still has to deal with the materialized views that read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Readers {
    /// They refuse the drop, or with `CASCADE` are dropped first.
    Check,
    /// The caller drops every one of them itself.
    Dropped,
}

/// `DROP [MATERIALIZED] VIEW` as a statement wrote it (see [`drop_view`]).
fn run_drop_view(
    p: &DropViewPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    drop_view(p, engine, txn, Readers::Check, None)
}

/// Forget what the materialized view `name` keeps under its name: its definition, the
/// `search_path` of its body, its incremental maintenance and its comment.
///
/// # Errors
/// Storage errors.
fn forget_materialized_view(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<(), Error> {
    delete_view_def(engine, txn, MATVIEW_CATALOG, name)?;
    delete_view_def(engine, txn, MATVIEW_PATH_CATALOG, name)?;
    forget_with_note(engine, txn, MATVIEW_TYPES_CATALOG, name)?;
    let (schema, bare) = matview_parts(engine, txn, name)?;
    object_schema::forget(engine, txn, object_schema::MATVIEW, name)?;
    ivm::unregister_ivm_view(engine, txn, name)?;
    comment::forget(engine, txn, &comment::matview_key(&schema, &bare))
}

/// The materialized view part of [`drop_view`]: `p` names a materialized view's definition.
fn drop_materialized_view(
    p: &DropViewPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    readers: Readers,
) -> Result<(), Error> {
    if let Some(schema) = matview_table(engine, txn, &p.name)? {
        if readers == Readers::Check {
            engine.lock_table(
                txn,
                schema.id,
                nusadb_core::engine::TableLockMode::AccessExclusive,
            )?;
            refuse_if_dropped_since_read(engine, txn, &schema.schema, &schema.name, schema.id)?;
            drop_deps::drop_definitions_over(
                engine,
                txn,
                column_deps::Dropped::Table(schema.id, &schema.schema, &schema.name),
                &[],
                &format!("materialized view \"{}\"", p.name),
                p.cascade,
            )?;
            drop_dependent_materialized_views(
                engine,
                txn,
                matview_tables::Read::Table(schema.id),
                &format!("materialized view \"{}\"", p.name),
                p.cascade,
            )?;
            drop_dependent_views(
                engine,
                txn,
                column_deps::Dropped::Table(schema.id, &schema.schema, &schema.name),
                &format!("materialized view \"{}\"", p.name),
                p.cascade,
            )?;
        }
        // A materialized view's backing table: drop it with its indexes, forget its definition,
        // and stop maintaining it incrementally.
        drop_backing_table(&schema, engine, txn)?;
        forget_materialized_view(engine, txn, &p.name)?;
        comment::forget_table(engine, txn, &schema.schema, &schema.name)?;
        ownership::forget(
            engine,
            txn,
            ast::ObjectKind::Table,
            &format!("{}.{}", schema.schema, schema.name),
        )?;
        return Ok(());
    }
    // A definition whose backing table is gone: an earlier release dropped the table with
    // `DROP TABLE`, or renamed it with `ALTER TABLE`, and left the definition under the name,
    // which then could be neither created nor dropped. Dropping the view forgets what is left.
    let (schema, name) = matview_parts(engine, txn, &p.name)?;
    forget_materialized_view(engine, txn, &p.name)?;
    ownership::forget(
        engine,
        txn,
        ast::ObjectKind::Table,
        &format!("{schema}.{name}"),
    )
}

/// `DROP [MATERIALIZED] VIEW`: drop the view's backing table and forget its definition (sqlparser
/// maps both `DROP VIEW` and `DROP MATERIALIZED VIEW` to the same statement). With
/// [`Readers::Check`], a materialized view that reads the view refuses the drop, unless `CASCADE`
/// drops it too.
fn drop_view(
    p: &DropViewPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    readers: Readers,
    found: Option<ViewFound>,
) -> Result<ExecutionResult, Error> {
    match &p.schema {
        Some(schema) => temp_schemas::check_pinned(engine, txn, schema)?,
        None => temp_schemas::check_key_pinned(engine, txn, &p.name)?,
    }
    // A statement naming a schema reaches neither a materialized view nor a view filed in another
    // schema under the same key.
    let view_here = match &p.schema {
        Some(schema) => filed_key_is(engine, txn, object_schema::VIEW, &p.name, schema)?,
        None => true,
    };
    // Only a materialized view has a backing table: a table that merely carries the name is never
    // taken by a view's drop.
    let matview = match &found {
        Some(found) => found.matview,
        None => {
            load_view_def(engine, txn, MATVIEW_CATALOG, &p.name)?.is_some()
                && match p.schema.as_deref() {
                    Some(schema) => matview_parts(engine, txn, &p.name)?.0 == schema,
                    None => true,
                }
        },
    };
    if matview && p.materialized != Some(false) {
        drop_materialized_view(p, engine, txn, readers)?;
        return Ok(ExecutionResult::MaterializedViewDropped);
    }
    if p.materialized == Some(true) {
        // Nothing of the name: a plain view under it was refused before the drop began.
        if !p.if_exists {
            return Err(Error::TableNotFound {
                name: p.name.clone(),
            });
        }
        crate::notice::skipped_missing(&format!("materialized view \"{}\"", p.name));
        return Ok(ExecutionResult::MaterializedViewDropped);
    }
    // The view's owner row, unless its key is a table's as well (see
    // `ownership::relation_owner_key`): that row and the grants under it stay the table's.
    let owner_key = if view_here {
        ownership::relation_owner_key(engine, txn, &p.name, Relation::View)?
    } else {
        None
    };
    // The rows of the view: as the check found them, or read once here.
    let view_rows = match found {
        Some(found) => found.view_rows,
        None if view_here => view_def_rows(engine, txn, VIEW_CATALOG, &p.name)?,
        None => CatalogRows::default(),
    };
    if view_here && readers == Readers::Check && !view_rows.tids.is_empty() {
        lock_view(
            engine,
            txn,
            &p.name,
            nusadb_core::engine::RowLockMode::Exclusive,
        )?;
        let (written, bare) = crate::analyzer::split_qualified(&p.name);
        let schema = object_schema::filed_in(engine, txn, object_schema::VIEW, &p.name)?
            .unwrap_or_else(|| written.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned());
        drop_deps::drop_definitions_over(
            engine,
            txn,
            column_deps::Dropped::View(&p.name, &schema, bare),
            &[],
            &format!("view \"{}\"", p.name),
            p.cascade,
        )?;
        drop_dependent_materialized_views(
            engine,
            txn,
            matview_tables::Read::View(&p.name),
            &format!("view \"{}\"", p.name),
            p.cascade,
        )?;
        drop_dependent_views(
            engine,
            txn,
            column_deps::Dropped::View(&p.name, &schema, bare),
            &format!("view \"{}\"", p.name),
            p.cascade,
        )?;
    }
    // No backing table — it may be a non-materialized view (catalog entry only).
    let removed = view_here && delete_catalog_rows(engine, txn, &view_rows)?;
    if view_here {
        object_schema::forget(engine, txn, object_schema::VIEW, &p.name)?;
        // Forget any explicit column-name list (no-op if the view declared none).
        delete_view_def(engine, txn, VIEW_COLUMNS_CATALOG, &p.name)?;
        // Forget any `WITH CHECK OPTION` flag (no-op if the view had none).
        delete_view_def(engine, txn, VIEW_CHECK_CATALOG, &p.name)?;
        // Forget whether it ran as its owner (no-op for one that runs as its reader).
        delete_view_def(engine, txn, VIEW_SECURITY_CATALOG, &p.name)?;
        // Forget the search path it was made under (no-op for one made without a record).
        forget_with_note(engine, txn, VIEW_PATH_CATALOG, &p.name)?;
        comment::forget(engine, txn, &comment::view_key(&p.name))?;
    }
    if removed && let Some(object) = owner_key {
        ownership::forget(engine, txn, ast::ObjectKind::Table, &object)?;
    }
    if !removed && !p.if_exists {
        return Err(Error::TableNotFound {
            name: p.name.clone(),
        });
    }
    if !removed {
        crate::notice::skipped_missing(&format!("view \"{}\"", p.name));
    }
    Ok(ExecutionResult::ViewDropped)
}

/// Engine-scoped system catalog of user-defined `ENUM` types: `(name, def)` where `def` is the
/// labels joined by [`ENUM_LABEL_SEP`] in declaration order. Same `(name, def)` text shape
/// as [`VIEW_CATALOG`].
const ENUM_CATALOG: &str = "nusadb_enums";

/// Separator joining an enum's labels in [`ENUM_CATALOG`]'s `def` column — the ASCII unit separator,
/// which does not occur in ordinary enum labels.
const ENUM_LABEL_SEP: char = '\u{1f}';

/// `CREATE TYPE name AS ENUM (...)`: persist the label set. Rejects a name already taken by
/// an enum or an existing table, mirroring catalog-object uniqueness.
fn run_create_enum(
    p: &ast::CreateEnum,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // Enums, composite types and domains share one namespace, as a table's row type does.
    require_type_name_free(engine, txn, &p.name, false)?;
    let joined = p.labels.join(&ENUM_LABEL_SEP.to_string());
    store_view_def(engine, txn, ENUM_CATALOG, &p.name, &joined)?;
    record_type(engine, txn, &p.name)?;
    Ok(ExecutionResult::TypeCreated)
}

/// The type key `key` (`schema.name`, bare in the default schema) must be free for a new type of
/// any kind (enum, composite or domain), and no table, view or materialized view of its schema may
/// hold its name: their row types share the namespace. A composite type is a relation as well, so
/// no sequence or index may hold its name either. The schema is held until the transaction ends,
/// so it cannot be dropped under the new type, and must exist.
///
/// Claimed under the key a relation of the name claims, and read as last committed, as
/// [`require_relation_name_free`] does.
///
/// # Errors
/// `3F000` for a missing schema; `42710` when a type or a relation with a row type holds it;
/// `42P07` when a sequence or an index holds the name of a composite type; `40001` while another
/// transaction is creating a type or a relation of the name; propagates storage errors.
fn require_type_name_free(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    composite: bool,
) -> Result<(), Error> {
    let (schema, name) = match crate::analyzer::split_qualified(key) {
        (Some(schema), name) => (schema, name),
        (None, name) => (nusadb_core::PUBLIC_SCHEMA, name),
    };
    claim_schema(engine, txn, schema)?;
    claim_name(engine, txn, "relation", "", key)?;
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    let relation = relation_named(engine, txn, schema, name)?;
    if type_exists(engine, txn, key)?
        || matches!(
            relation,
            Some(Relation::Table | Relation::View | Relation::MaterializedView)
        )
    {
        return Err(Error::ObjectExists(format!("type {key:?} already exists")));
    }
    if composite && relation.is_some() {
        return Err(Error::Coded {
            message: format!("relation \"{key}\" already exists"),
            sqlstate: "42P07",
        });
    }
    Ok(())
}

/// Record the type just filed under `key`: its owner, and outside the default schema the schema
/// its dotted key reads as.
///
/// # Errors
/// Storage errors.
fn record_type(engine: &dyn StorageEngine, txn: TxnId, key: &str) -> Result<(), Error> {
    if let (Some(schema), _) = crate::analyzer::split_qualified(key) {
        object_schema::record(engine, txn, object_schema::TYPE, key, schema)?;
    }
    ownership::record(engine, txn, ast::ObjectKind::Type, key)
}

/// Forget what [`record_type`] recorded for the type filed under `key`, and its comment.
///
/// # Errors
/// Storage errors.
fn forget_type(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    domain: bool,
) -> Result<(), Error> {
    let (schema, name) = type_parts(engine, txn, key)?;
    let comment = if domain {
        comment::domain_key(&schema, &name)
    } else {
        comment::type_key(&schema, &name)
    };
    comment::forget(engine, txn, &comment)?;
    object_schema::forget(engine, txn, object_schema::TYPE, key)?;
    ownership::forget(engine, txn, ast::ObjectKind::Type, key)
}

/// The schema of the type (an enum type, a composite type or a domain) filed under `key`, or
/// `None` when no type is (see [`crate::Catalog::type_schema`]).
///
/// # Errors
/// Storage errors.
pub fn type_schema(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<Option<String>, Error> {
    if !type_exists(engine, txn, key)? {
        return Ok(None);
    }
    Ok(Some(type_parts(engine, txn, key)?.0))
}

/// The schema and the definition of the type filed under `key`, or `None` when no type is (see
/// [`crate::Catalog::type_identity`]): the kind of the type and its row in that kind's registry.
///
/// # Errors
/// Storage errors.
pub fn type_identity(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<Option<(String, String)>, Error> {
    let mut definition = None;
    for (kind, catalog) in [
        ("enum", ENUM_CATALOG),
        ("composite", COMPOSITE_CATALOG),
        ("domain", DOMAIN_CATALOG),
    ] {
        if let Some(def) = load_view_def(engine, txn, catalog, key)? {
            definition = Some(format!("{kind}\u{0}{def}"));
            break;
        }
    }
    let Some(definition) = definition else {
        return Ok(None);
    };
    Ok(Some((type_parts(engine, txn, key)?.0, definition)))
}

/// Whether a type of any kind (enum, composite or domain) is named `name`.
fn type_exists(engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<bool, Error> {
    Ok(lookup_enum(engine, txn, name)?.is_some()
        || composite_defined(engine, txn, name)?
        || lookup_domain(engine, txn, name)?.is_some())
}

/// `DROP TYPE [IF EXISTS] name`: forget a user-defined enum or composite type. Both share
/// the one type namespace, so this drops whichever the name denotes. A composite type still
/// referenced by a table column is refused with a dependency error (naming the table + column),
/// mirroring the reference engine's `DROP TYPE` dependency check.
fn run_drop_type(
    p: &ast::DropType,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    if p.missing {
        if !p.if_exists {
            return Err(Error::ObjectNotFound(format!(
                "type {:?} does not exist",
                p.name
            )));
        }
        crate::notice::skipped_missing(&format!("type \"{}\"", p.name));
        return Ok(ExecutionResult::TypeDropped);
    }
    if lookup_enum(engine, txn, &p.name)?.is_some() || composite_defined(engine, txn, &p.name)? {
        ownership::require(engine, txn, ast::ObjectKind::Type, &p.name, "drop")?;
    } else if lookup_domain(engine, txn, &p.name)?.is_some() {
        // A domain is a type too, and `DROP TYPE` takes it.
        let domain = ast::DropDomain {
            name: p.name.clone(),
            if_exists: p.if_exists,
            missing: false,
        };
        run_drop_domain(&domain, engine, txn)?;
        return Ok(ExecutionResult::TypeDropped);
    }
    let removed = drop_type_now(engine, txn, &p.name)?;
    if !removed && !p.if_exists {
        return Err(Error::ObjectNotFound(format!(
            "type {:?} does not exist",
            p.name
        )));
    }
    if !removed {
        crate::notice::skipped_missing(&format!("type \"{}\"", p.name));
    }
    Ok(ExecutionResult::TypeDropped)
}

/// Drop the enum or composite type filed under `key`, refusing one a column or another type still
/// uses, with its comment, owner and schema record. Whether one was there. The caller has checked
/// that the session may drop it.
///
/// # Errors
/// `2BP01` when a column or a composite field uses it; propagates storage errors.
fn drop_type_now(engine: &dyn StorageEngine, txn: TxnId, key: &str) -> Result<bool, Error> {
    // Before the dependents are looked for: a column or field another transaction is giving the
    // type, which this one cannot see yet, holds the type and stops the drop.
    lock_type(
        engine,
        txn,
        key,
        nusadb_core::engine::RowLockMode::Exclusive,
    )?;
    // The dependents are read as committed now, so one made after this statement read the
    // catalogs is found too.
    let latest = crate::rbac::LatestReads::begin(engine, txn)?;
    // A view, a policy, a trigger or a routine naming it.
    refuse_type_named(engine, txn, key)?;
    // A composite type still used by a column cannot be dropped — report the first dependent column.
    // Read the stored definition only: resolving the whole nested type is not needed to drop it.
    if composite_defined(engine, txn, key)?
        && let Some((table, column)) = first_composite_dependent(engine, txn, key)?
    {
        return Err(Error::DependentObjects(format!(
            "cannot drop type \"{key}\" because column \"{column}\" of table \"{table}\" depends on it"
        )));
    }
    // Nor one that is the type of another composite type's field.
    if let Some((owner, field)) = first_composite_field_dependent(engine, txn, key)? {
        return Err(Error::DependentObjects(format!(
            "cannot drop type \"{key}\" because field \"{field}\" of type \"{owner}\" depends on it"
        )));
    }
    // Likewise an enum type still used by a column: since an enum column is a real `ColumnType::Enum`
    // recorded in the per-column enum catalog, dropping the type out from under it would leave a
    // dangling reference whose later writes fail with a misleading label error.
    if lookup_enum(engine, txn, key)?.is_some()
        && let Some((table, column)) = first_enum_dependent(engine, txn, key)?
    {
        return Err(Error::DependentObjects(format!(
            "cannot drop type \"{key}\" because column \"{column}\" of table \"{table}\" depends on it"
        )));
    }
    drop(latest);
    if type_exists(engine, txn, key)? {
        forget_type(engine, txn, key, false)?;
    }
    Ok(delete_view_def(engine, txn, ENUM_CATALOG, key)?
        | delete_view_def(engine, txn, COMPOSITE_CATALOG, key)?)
}

/// Refuse (`2BP01`) to drop the type or domain filed under `key` while a view, a materialized view,
/// a policy, a trigger or a routine names it (see [`drop_deps::refuse_if_named`]).
///
/// # Errors
/// `2BP01` naming the dependent; storage errors.
fn refuse_type_named(engine: &dyn StorageEngine, txn: TxnId, key: &str) -> Result<(), Error> {
    let (schema, name) =
        object_schema::default_schema_parts(engine, txn, object_schema::TYPE, key)?;
    drop_deps::refuse_if_named(
        engine,
        txn,
        drop_deps::Kind::Type,
        &schema,
        &name,
        &format!("type \"{key}\""),
    )
}

/// The ordered labels of a user-defined enum type, or `None` if no such type exists.
pub fn lookup_enum(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<Vec<String>>, Error> {
    Ok(load_view_def(engine, txn, ENUM_CATALOG, name)?
        .map(|def| def.split(ENUM_LABEL_SEP).map(str::to_owned).collect()))
}

/// Engine-scoped system catalog of user-defined composite types: `(name, def)` where `def` is the
/// fields joined by [`ENUM_LABEL_SEP`] as alternating `field_name`, `field_type_sql`, in declared
/// order. Same `(name, def)` shape as [`ENUM_CATALOG`].
const COMPOSITE_CATALOG: &str = "nusadb_composites";

/// Engine-scoped catalog mapping a composite-typed table column to its type name:
/// key = `schema`/`table`/`column` joined by [`ENUM_LABEL_SEP`], value = the composite type name.
/// This is what lets a read know a `TEXT`-stored column actually holds a composite value.
const COMPOSITE_COLUMN_CATALOG: &str = "nusadb_composite_columns";

/// The catalog key for a composite column, `schema`/`table`/`column` joined by [`ENUM_LABEL_SEP`].
fn composite_column_key(schema: &str, table: &str, column: &str) -> String {
    [schema, table, column].join(&ENUM_LABEL_SEP.to_string())
}

/// `CREATE TYPE name AS (field type, ...)` — persist the composite type's fields. Rejects a name
/// already taken by a composite, an enum, a domain, or an existing table (one type namespace).
fn run_create_composite(
    p: &ast::CreateComposite,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // Enums, composite types and domains share one namespace, as a table's row type does.
    require_type_name_free(engine, txn, &p.name, true)?;
    // A field type that is not a built-in must name an existing composite type: the parser lets
    // such a name through because only the catalog knows the user-defined types. The field is
    // resolved one level below the new type, exactly as a later lookup of the new type resolves it,
    // so a type that would nest too deeply is refused here rather than created unusable.
    for (_, type_sql) in &p.fields {
        if let Err(e) = crate::parser::parse_column_type(type_sql) {
            if lookup_composite_at(engine, txn, &p.name, type_sql, 1)?.is_none() {
                return Err(e);
            }
            hold_type(engine, txn, type_sql)?;
        }
    }
    // Encode the fields as alternating name / type-SQL, separated by the unit separator.
    let mut parts = Vec::with_capacity(p.fields.len() * 2);
    for (name, type_sql) in &p.fields {
        parts.push(name.clone());
        parts.push(type_sql.clone());
    }
    let encoded = parts.join(&ENUM_LABEL_SEP.to_string());
    store_view_def(engine, txn, COMPOSITE_CATALOG, &p.name, &encoded)?;
    record_type(engine, txn, &p.name)?;
    Ok(ExecutionResult::TypeCreated)
}

/// The fields of a user-defined composite type, or `None` if none exists.
///
/// Returns `(field_name, type)` in declared order. Each field's type SQL is re-parsed via
/// [`crate::parser::parse_column_type`]; a field whose type is another composite type is resolved
/// to that type's own fields, recursively.
pub fn lookup_composite(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<Vec<(String, crate::composite::FieldType)>>, Error> {
    lookup_composite_at(engine, txn, name, name, 0)
}

/// Whether a composite type named `name` is stored, read from its definition alone (its nested
/// field types are not resolved).
fn composite_defined(engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<bool, Error> {
    Ok(load_view_def(engine, txn, COMPOSITE_CATALOG, name)?.is_some())
}

/// How deeply composite types may nest inside one another. `CREATE TYPE` only accepts a field of a
/// composite type that already exists, so the nesting cannot form a cycle; the bound keeps a
/// damaged catalog from recursing without end.
const MAX_COMPOSITE_NESTING: usize = 32;

/// [`lookup_composite`] of `name`, found `depth` composite levels below the type `root` that was
/// looked up (`depth` 0 is `root` itself). Past [`MAX_COMPOSITE_NESTING`] levels the lookup fails,
/// naming `root`.
fn lookup_composite_at(
    engine: &dyn StorageEngine,
    txn: TxnId,
    root: &str,
    name: &str,
    depth: usize,
) -> Result<Option<Vec<(String, crate::composite::FieldType)>>, Error> {
    use crate::composite::FieldType;
    if depth > MAX_COMPOSITE_NESTING {
        return Err(Error::LimitExceeded(format!(
            "composite type \"{root}\" nests more than {MAX_COMPOSITE_NESTING} levels deep"
        )));
    }
    let Some(def) = load_view_def(engine, txn, COMPOSITE_CATALOG, name)? else {
        return Ok(None);
    };
    // The stored form is alternating `name`, `type_sql`, so it always has an even part count. Parse
    // each `(name, type_sql)` pair.
    let parts: Vec<&str> = def.split(ENUM_LABEL_SEP).collect();
    let mut fields = Vec::with_capacity(parts.len() / 2);
    for pair in parts.chunks_exact(2) {
        if let [name, type_sql] = pair {
            let ty = match crate::parser::parse_column_type(type_sql) {
                Ok(ty) => FieldType::Scalar(ty),
                Err(e) => match lookup_composite_at(engine, txn, root, type_sql, depth + 1)? {
                    Some(nested) => FieldType::Composite {
                        name: (*type_sql).to_owned(),
                        fields: nested,
                    },
                    None => return Err(e),
                },
            };
            fields.push(((*name).to_owned(), ty));
        }
    }
    Ok(Some(fields))
}

/// A composite type's fields as stored: `(field_name, declared_type_sql)` in declared order.
pub(super) type CompositeFields = Vec<(String, String)>;

/// Every user-defined composite type, sorted by name, with its fields. Backs
/// `information_schema.attributes` and `information_schema.user_defined_types`.
pub(super) fn all_composites(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(String, CompositeFields)>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, COMPOSITE_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut types = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if let [ast::Value::Text(name), ast::Value::Text(def)] = row.as_slice() {
            let parts: Vec<&str> = def.split(ENUM_LABEL_SEP).collect();
            let fields = parts
                .chunks_exact(2)
                .filter_map(|pair| match pair {
                    [field, type_sql] => Some(((*field).to_owned(), (*type_sql).to_owned())),
                    _ => None,
                })
                .collect();
            types.push((name.clone(), fields));
        }
    }
    types.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(types)
}

/// The first composite type with a field of composite type `name`, as `(type, field)`, or `None`
/// when no composite type uses it. `DROP TYPE` refuses to drop a type another one is built from.
fn first_composite_field_dependent(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<(String, String)>, Error> {
    Ok(all_composites(engine, txn)?
        .into_iter()
        .find_map(|(owner, fields)| {
            fields
                .into_iter()
                .find(|(_, type_sql)| type_sql == name)
                .map(|(field, _)| (owner, field))
        }))
}

/// Record that base-table column `(schema, table, column)` is of composite type `type_name`.
fn store_composite_column(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    column: &str,
    type_name: &str,
) -> Result<(), Error> {
    hold_type(engine, txn, type_name)?;
    let key = composite_column_key(schema, table, column);
    store_view_def(engine, txn, COMPOSITE_COLUMN_CATALOG, &key, type_name)
}

/// The key-lock namespace in which a statement giving a column or a composite field a user-defined
/// type meets a statement dropping that type. No table is ever given this id.
const TYPE_LOCK_SPACE: nusadb_core::TableId = nusadb_core::TableId(u64::MAX - 107);

/// Take the user-defined type filed under `key` for `txn` until it ends: shared by a statement that
/// makes something use it, exclusively by one that drops it. The two never both go on (`40001` for
/// the later one), so a column or field made in a transaction the drop cannot see, or a drop the
/// statement cannot see, is never left using a type that is gone.
fn lock_type(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    mode: nusadb_core::engine::RowLockMode,
) -> Result<(), Error> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    engine.lock_key(txn, TYPE_LOCK_SPACE, hasher.finish(), mode)?;
    Ok(())
}

/// Take the type filed under `key` shared for a column or field being given it, and make sure it
/// is still there: a drop that committed after this statement read the catalogs is `40001`.
fn hold_type(engine: &dyn StorageEngine, txn: TxnId, key: &str) -> Result<(), Error> {
    lock_type(engine, txn, key, nusadb_core::engine::RowLockMode::Shared)?;
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    if type_exists(engine, txn, key)? {
        Ok(())
    } else {
        Err(nusadb_core::Error::SerializationConflict { txn }.into())
    }
}

/// Engine-scoped catalog mapping an enum-typed table column to its enum type name:
/// key = `schema`/`table`/`column` joined by [`ENUM_LABEL_SEP`] (reusing [`composite_column_key`]),
/// value = the enum type name. A [`ColumnType::Enum`](nusadb_core::ColumnType) column carries no
/// type name in the physical schema, so this is what lets a write resolve a label to its ordinal and
/// lets `SHOW COLUMNS` / `information_schema` render the declared enum type.
const ENUM_COLUMN_CATALOG: &str = "nusadb_enum_columns";

/// Record that base-table column `(schema, table, column)` is of enum type `type_name`.
fn store_enum_column(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    column: &str,
    type_name: &str,
) -> Result<(), Error> {
    hold_type(engine, txn, type_name)?;
    let key = composite_column_key(schema, table, column);
    store_view_def(engine, txn, ENUM_COLUMN_CATALOG, &key, type_name)
}

/// The enum type name of base-table column `(schema, table, column)`, or `None` if that column is not
/// of an enum type.
pub fn lookup_enum_column(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    column: &str,
) -> Result<Option<String>, Error> {
    let key = composite_column_key(schema, table, column);
    load_view_def(engine, txn, ENUM_COLUMN_CATALOG, &key)
}

/// `ALTER TABLE … RENAME TO`: re-key the enum and composite type tags of `schema.old`'s columns
/// under `schema.new`, so its columns keep resolving their labels and fields and a later table
/// taking the old name starts with none.
pub(super) fn rename_column_type_tags(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let old_prefix = format!("{schema}{ENUM_LABEL_SEP}{old}{ENUM_LABEL_SEP}");
    let new_prefix = format!("{schema}{ENUM_LABEL_SEP}{new}{ENUM_LABEL_SEP}");
    for catalog in [ENUM_COLUMN_CATALOG, COMPOSITE_COLUMN_CATALOG] {
        let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
            continue;
        };
        let mut moving = Vec::new();
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
            if let [ast::Value::Text(key), ast::Value::Text(value)] = row.as_slice()
                && let Some(column) = key.strip_prefix(&old_prefix)
            {
                moving.push((tid, format!("{new_prefix}{column}"), value.clone()));
            }
        }
        drop(scan);
        for (tid, key, value) in moving {
            engine.delete(txn, cat.id, tid)?;
            store_view_def(engine, txn, catalog, &key, &value)?;
        }
    }
    Ok(())
}

/// Move the enum and composite type tags of column `from` of `(schema, table)` to `to` (`Some`)
/// when the column is renamed, or remove them (`None`) when it is dropped, so the column keeps
/// resolving its labels and fields and a later column taking the old name is not mis-tagged.
pub(super) fn move_column_type_tags(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    from: &str,
    to: Option<&str>,
) -> Result<(), Error> {
    let old_key = composite_column_key(schema, table, from);
    for catalog in [ENUM_COLUMN_CATALOG, COMPOSITE_COLUMN_CATALOG] {
        let Some(type_name) = load_view_def(engine, txn, catalog, &old_key)? else {
            continue;
        };
        delete_view_def(engine, txn, catalog, &old_key)?;
        if let Some(to) = to {
            let new_key = composite_column_key(schema, table, to);
            store_view_def(engine, txn, catalog, &new_key, &type_name)?;
        }
    }
    Ok(())
}

/// Keep the `USING hnsw` vector indexes of `table` pointing at the right column after the column
/// at `dropped` (an ordinal) goes: an index on that column is dropped, and one on a later column
/// follows it down one position, since the catalog records the column by ordinal.
///
/// Only the indexes on the table `table` of `schema` move; one on a table of the same name in
/// another schema is not touched.
pub(super) fn shift_vector_indexes_for_drop(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    dropped: usize,
) -> Result<(), Error> {
    let affected: Vec<VectorIndexListing> = list_vector_indexes(engine, txn)?
        .into_iter()
        .filter(|index| {
            index.schema == schema && index.table == table && index.column_ordinal >= dropped
        })
        .collect();
    for index in affected {
        if index.column_ordinal == dropped {
            delete_vector_index(engine, txn, &index.name)?;
            continue;
        }
        let def = encode_vector_index_def(
            &index.schema,
            &index.table,
            index.column_ordinal - 1,
            index.dim,
            index.metric,
        );
        store_view_def(engine, txn, VECTOR_INDEX_CATALOG, &index.name, &def)?;
    }
    Ok(())
}

/// Remove every per-column enum row for base table `(schema, table)`. Mirrors
/// [`delete_composite_columns_for_table`]: the per-column catalog outlives the table's own lifecycle,
/// so a dropped/recreated table would otherwise leave stale rows that mis-tag a later same-named
/// column. Returns the number removed.
fn delete_enum_columns_for_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
) -> Result<usize, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, ENUM_COLUMN_CATALOG)? else {
        return Ok(0);
    };
    let prefix = format!("{schema}{ENUM_LABEL_SEP}{table}{ENUM_LABEL_SEP}");
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if matches!(row.first(), Some(ast::Value::Text(key)) if key.starts_with(&prefix)) {
            victims.push(tid);
        }
    }
    let removed = victims.len();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(removed)
}

/// Remove the enum and composite rows of every column of every table of `schema`, for a schema
/// whose tables are gone. Returns the number removed.
pub(super) fn delete_column_types_in_schema(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
) -> Result<usize, Error> {
    let prefix = format!("{schema}{ENUM_LABEL_SEP}");
    let mut removed = 0;
    for catalog in [ENUM_COLUMN_CATALOG, COMPOSITE_COLUMN_CATALOG] {
        let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
            continue;
        };
        let mut victims = Vec::new();
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((tid, bytes)) = scan.try_next()? {
            let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
            if matches!(row.first(), Some(ast::Value::Text(key)) if key.starts_with(&prefix)) {
                victims.push(tid);
            }
        }
        drop(scan);
        removed += victims.len();
        for tid in victims {
            engine.delete(txn, cat.id, tid)?;
        }
    }
    Ok(removed)
}

/// Remove every per-column composite row for base table `(schema, table)`.
///
/// The per-column catalog is decoupled from the table's own lifecycle, so a table that is dropped or
/// recreated would otherwise leave rows behind — and a later table of the same name whose column of
/// the same name is *not* composite would then be mis-tagged as composite. Scrubbing on drop and
/// before a (re)create keeps the catalog consistent with the live tables. Returns the number removed.
fn delete_composite_columns_for_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
) -> Result<usize, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, COMPOSITE_COLUMN_CATALOG)? else {
        return Ok(0);
    };
    // Keys are `schema<sep>table<sep>column`; match every column of this exact `(schema, table)`.
    let prefix = format!("{schema}{ENUM_LABEL_SEP}{table}{ENUM_LABEL_SEP}");
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if matches!(row.first(), Some(ast::Value::Text(key)) if key.starts_with(&prefix)) {
            victims.push(tid);
        }
    }
    let removed = victims.len();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(removed)
}

/// The composite type name of base-table column `(schema, table, column)`, or `None` if that column
/// is not composite.
pub fn lookup_composite_column(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    column: &str,
) -> Result<Option<String>, Error> {
    let key = composite_column_key(schema, table, column);
    load_view_def(engine, txn, COMPOSITE_COLUMN_CATALOG, &key)
}

/// The first `(table, column)` still declaring composite type `name`, or `None` if none does — used
/// by `DROP TYPE` to report the dependency that blocks the drop. Scans the per-column catalog and
/// returns the first row whose value is `name`.
fn first_composite_dependent(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<(String, String)>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, COMPOSITE_COLUMN_CATALOG)? else {
        return Ok(None);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if let [ast::Value::Text(key), ast::Value::Text(type_name)] = row.as_slice()
            && type_name == name
        {
            let mut parts = key.split(ENUM_LABEL_SEP);
            let schema = parts.next().unwrap_or_default();
            let table = parts.next().unwrap_or_default();
            let column = parts.next().unwrap_or_default();
            // DROP TABLE scrubs a table's per-column rows, but a schema-CASCADE drop bypasses that
            // path, so an orphan row can still outlive its table; only a row whose table still exists
            // is a live dependency.
            if engine.lookup_table_as_of_in(txn, schema, table)?.is_some() {
                return Ok(Some((table.to_owned(), column.to_owned())));
            }
        }
    }
    Ok(None)
}

/// The first `(table, column)` still declaring enum type `name`, or `None` if none does — used by
/// `DROP TYPE` to block dropping an enum still in use. Mirrors [`first_composite_dependent`] over the
/// per-column enum catalog.
fn first_enum_dependent(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<(String, String)>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, ENUM_COLUMN_CATALOG)? else {
        return Ok(None);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &VIEW_CATALOG_SCHEMA)?;
        if let [ast::Value::Text(key), ast::Value::Text(type_name)] = row.as_slice()
            && type_name == name
        {
            let mut parts = key.split(ENUM_LABEL_SEP);
            let schema = parts.next().unwrap_or_default();
            let table = parts.next().unwrap_or_default();
            let column = parts.next().unwrap_or_default();
            // A row whose table still exists is a live dependency (an orphan can outlive its table
            // through a schema-CASCADE drop that bypasses per-table scrubbing).
            if engine.lookup_table_as_of_in(txn, schema, table)?.is_some() {
                return Ok(Some((table.to_owned(), column.to_owned())));
            }
        }
    }
    Ok(None)
}

pub(super) const DOMAIN_CATALOG: &str = "nusadb_domains";

/// A user-defined domain resolved from [`DOMAIN_CATALOG`]: its base type (as SQL text), whether it
/// forbids `NULL`, and its `CHECK` predicates (each over the `VALUE` placeholder).
pub(crate) struct DomainDef {
    /// The base type as canonical SQL text, re-parsed when a column resolves against the domain.
    pub base_type_sql: String,
    /// Whether the domain forbids `NULL`.
    pub not_null: bool,
    /// The domain's `CHECK` predicates (SQL text over `VALUE`).
    pub checks: Vec<String>,
}

/// `CREATE DOMAIN name AS base_type [NOT NULL] [CHECK …]` — persist the domain. Rejects a name
/// already taken by another domain, an enum, or a table (one type namespace).
fn run_create_domain(
    p: &ast::CreateDomain,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // Enums, composite types and domains share one namespace, as a table's row type does.
    require_type_name_free(engine, txn, &p.name, false)?;
    // Encode `base_type`, then `not_null`, then each CHECK, separated by the unit separator.
    let mut fields = Vec::with_capacity(2 + p.checks.len());
    fields.push(p.base_type_sql.clone());
    fields.push(if p.not_null { "1" } else { "0" }.to_owned());
    fields.extend(p.checks.iter().cloned());
    let encoded = fields.join(&ENUM_LABEL_SEP.to_string());
    store_view_def(engine, txn, DOMAIN_CATALOG, &p.name, &encoded)?;
    record_type(engine, txn, &p.name)?;
    Ok(ExecutionResult::DomainCreated)
}

/// `DROP DOMAIN [IF EXISTS] name` — forget a user-defined domain.
fn run_drop_domain(
    p: &ast::DropDomain,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    if p.missing {
        if !p.if_exists {
            return Err(Error::ObjectNotFound(format!(
                "domain {:?} does not exist",
                p.name
            )));
        }
        crate::notice::skipped_missing(&format!("type \"{}\"", p.name));
        return Ok(ExecutionResult::DomainDropped);
    }
    if lookup_domain(engine, txn, &p.name)?.is_some() {
        ownership::require(engine, txn, ast::ObjectKind::Type, &p.name, "drop")?;
    } else if type_exists(engine, txn, &p.name)? {
        return Err(Error::WrongObjectType(format!(
            "\"{}\" is not a domain",
            p.name
        )));
    }
    let removed = drop_domain_now(engine, txn, &p.name)?;
    if !removed && !p.if_exists {
        return Err(Error::ObjectNotFound(format!(
            "domain {:?} does not exist",
            p.name
        )));
    }
    if !removed {
        crate::notice::skipped_missing(&format!("type \"{}\"", p.name));
    }
    Ok(ExecutionResult::DomainDropped)
}

/// Drop the domain filed under `key`, with its comment, owner and schema record. Whether one was
/// there. The caller has checked that the session may drop it.
///
/// # Errors
/// Storage errors.
fn drop_domain_now(engine: &dyn StorageEngine, txn: TxnId, key: &str) -> Result<bool, Error> {
    if lookup_domain(engine, txn, key)?.is_some() {
        refuse_type_named(engine, txn, key)?;
        forget_type(engine, txn, key, true)?;
    }
    delete_view_def(engine, txn, DOMAIN_CATALOG, key)
}

/// The base type of the domain `name`, or `None` when there is no such domain.
///
/// # Errors
/// Storage errors; the domain's stored base type not reading as a type.
pub fn domain_base_type(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<ColumnType>, Error> {
    lookup_domain(engine, txn, name)?
        .map(|domain| crate::parser::parse_column_type(&domain.base_type_sql))
        .transpose()
}

/// The definition of a user-defined domain, or `None` if no such domain exists.
pub(crate) fn lookup_domain(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<DomainDef>, Error> {
    let Some(def) = load_view_def(engine, txn, DOMAIN_CATALOG, name)? else {
        return Ok(None);
    };
    let mut parts = def.split(ENUM_LABEL_SEP);
    let base_type_sql = parts.next().unwrap_or_default().to_owned();
    let not_null = parts.next() == Some("1");
    let checks = parts.map(str::to_owned).collect();
    Ok(Some(DomainDef {
        base_type_sql,
        not_null,
        checks,
    }))
}

// === Internal helpers =====================================================

fn column_types(table: &TableSchema) -> Vec<ColumnType> {
    table.columns.iter().map(|c| c.ty).collect()
}

fn column_at(table: &TableSchema, index: usize) -> Result<&ColumnDef, Error> {
    table
        .columns
        .get(index)
        .ok_or_else(|| internal_index(index))
}

/// Error for an out-of-range ordinal the analyzer should have ruled out — a
/// planner/analyzer bug, surfaced rather than panicking.
fn internal_index(index: usize) -> Error {
    Error::Internal(format!("row/column index {index} out of bounds"))
}

fn set_at(row: &mut Row, index: usize, value: ast::Value) -> Result<(), Error> {
    let slot = row
        .get_mut(index)
        .ok_or_else(|| Error::Internal(format!("row index {index} out of bounds")))?;
    *slot = value;
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::significant_drop_tightening,
    reason = "in-memory test mock; lock hold time is not a correctness concern"
)]
mod tests;
