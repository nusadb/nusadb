//! `sqllogictest` correctness suite for the NusaDB SQL surface.
//!
//! Each `.slt` file under `tests/slt/` is a self-contained scenario: it builds
//! its own [`BtreeEngine`] (fresh state, no cross-file leakage), drives
//! SQL through `parse → analyze → plan → execute`, and asserts the engine's
//! output matches the file's expected rows.
//!
//! This is the *SQL correctness* gate — one of the six test layers
//! per the SQL support policy. The corpus mirrors the SQL Support Priority
//! ordering: `p1_ddl`, `p2_dml`, `p3_filter`, `p4_join_agg`.

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    reason = "integration test harness: panic-on-failure IS the assertion mechanism"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::ast::Value;
use nusadb_sql::{Catalog, ExecutionResult, IndexInfo, Session, analyze, parse, plan};
use sqllogictest::{DBOutput, DefaultColumnType, Runner};

/// One `.slt` connection: a freshly-built [`BtreeEngine`] plus a
/// [`Session`] that survives across `statement` blocks so explicit
/// `BEGIN ... COMMIT` works the way a real client would observe.
///
/// The engine is `Box::leak`-promoted to `&'static` so the session can borrow
/// it without a self-referential struct dance. Each `.slt` file allocates
/// exactly one engine — the leak is bounded by the test binary's lifetime.
struct SltConnection {
    engine: &'static BtreeEngine,
    session: Session<'static>,
}

impl SltConnection {
    fn new() -> Self {
        let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
        let session = Session::new(engine);
        Self { engine, session }
    }
}

/// Bridges the analyzer's narrow [`Catalog`] port to the full engine.
///
/// `txn` is the session's open explicit transaction (if any): when set, schema names resolve under
/// that transaction's snapshot (`lookup_table_as_of`) so DDL done earlier in the same `BEGIN ...`
/// block is visible to later statements — matching the wire server's `EngineCatalog`. In
/// auto-commit (`None`) the latest-committed view is correct.
struct SltCatalog<'a> {
    engine: &'a dyn StorageEngine,
    txn: Option<nusadb_core::TxnId>,
    /// The session's ordered `search_path` schemas (from `SET search_path`), so a bare name resolves
    /// through them in order before `public`.
    search_path: Vec<String>,
    /// The session's `timezone` setting, handed to the analyzer's pin explicitly — statements may
    /// run on different runner threads, so the thread-local default cannot be trusted here.
    timezone: Option<String>,
}

impl SltCatalog<'_> {
    fn resolve(&self, name: &str) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.resolve_in(nusadb_core::PUBLIC_SCHEMA, name)
    }

    /// The table's SQL-maintained secondary indexes, the ones safe to scan.
    fn scannable_indexes(&self, schema: &TableSchema) -> Result<Vec<IndexInfo>, nusadb_sql::Error> {
        // Constraint-backing (PK/UNIQUE/FK) indexes are left out, so a query keeps the plan this
        // corpus was written against; every other index is offered exactly as the server's
        // catalog offers it (a partial one with its predicate).
        let backing: std::collections::HashSet<_> = self
            .engine
            .list_constraints(schema.id)?
            .into_iter()
            .filter_map(|c| c.index)
            .collect();
        let offered = if let Some(txn) = self.txn {
            nusadb_sql::catalog_list_indexes_in(self.engine, txn, &schema.schema, &schema.name)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out =
                nusadb_sql::catalog_list_indexes_in(self.engine, txn, &schema.schema, &schema.name);
            let _ = self.engine.commit(txn);
            out
        }?;
        let mut out = Vec::new();
        for info in offered {
            if self
                .engine
                .lookup_index(&info.name)?
                .is_some_and(|id| backing.contains(&id))
            {
                continue;
            }
            out.push(info);
        }
        Ok(out)
    }

    fn resolve_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.txn
            .map_or_else(
                || self.engine.lookup_table_in(schema, name),
                |txn| self.engine.lookup_table_as_of_in(txn, schema, name),
            )
            .map_err(Into::into)
    }
}

impl Catalog for SltCatalog<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.resolve(name)
    }

    fn prepared_transactions(
        &self,
    ) -> Result<Vec<nusadb_core::PreparedTransaction>, nusadb_sql::Error> {
        self.engine.list_prepared().map_err(Into::into)
    }

    fn lookup_table_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.resolve_in(schema, name)
    }

    fn search_path(&self) -> Vec<String> {
        self.search_path.clone()
    }

    fn session_timezone(&self) -> Option<String> {
        self.timezone.clone()
    }

    fn list_indexes(&self, name: &str) -> Result<Vec<IndexInfo>, nusadb_sql::Error> {
        let Some(schema) = self.resolve(name)? else {
            return Ok(Vec::new());
        };
        self.scannable_indexes(&schema)
    }

    fn list_indexes_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Vec<IndexInfo>, nusadb_sql::Error> {
        let Some(table) = self.resolve_in(schema, name)? else {
            return Ok(Vec::new());
        };
        self.scannable_indexes(&table)
    }

    fn lookup_function(
        &self,
        name: &str,
    ) -> Result<Option<nusadb_sql::FunctionDef>, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::lookup_function_definition(self.engine, txn, name)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::lookup_function_definition(self.engine, txn, name);
            let _ = self.engine.commit(txn);
            out
        }
    }

    fn any_inheritance(&self) -> Result<bool, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::inheritance_any(self.engine, txn)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::inheritance_any(self.engine, txn);
            let _ = self.engine.commit(txn);
            out
        }
    }

    fn inheritance_descendants(&self, table: &str) -> Result<Vec<String>, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::inheritance_descendants(self.engine, txn, table)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::inheritance_descendants(self.engine, txn, table);
            let _ = self.engine.commit(txn);
            out
        }
    }

    fn partition_key_columns(&self, table: &str) -> Result<Option<Vec<String>>, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::partition_key_columns(self.engine, txn, table)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::partition_key_columns(self.engine, txn, table);
            let _ = self.engine.commit(txn);
            out
        }
    }

    fn partitions_to_prune(
        &self,
        parent: &str,
        constraints: &[nusadb_sql::PruneConstraint],
    ) -> Result<Vec<String>, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::partitions_to_prune(self.engine, txn, parent, constraints)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::partitions_to_prune(self.engine, txn, parent, constraints);
            let _ = self.engine.commit(txn);
            out
        }
    }

    // User-defined type registries (composite + enum), so `ROW(...)::T`, `(col).field`, and enum
    // casts resolve here exactly as they do on the wire.
    fn lookup_composite(
        &self,
        name: &str,
    ) -> Result<Option<Vec<(String, nusadb_sql::composite::FieldType)>>, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::lookup_composite(self.engine, txn, name)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::lookup_composite(self.engine, txn, name);
            let _ = self.engine.commit(txn);
            out
        }
    }

    fn lookup_composite_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::lookup_composite_column(self.engine, txn, schema, table, column)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::lookup_composite_column(self.engine, txn, schema, table, column);
            let _ = self.engine.commit(txn);
            out
        }
    }

    fn lookup_enum_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::lookup_enum_column(self.engine, txn, schema, table, column)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::lookup_enum_column(self.engine, txn, schema, table, column);
            let _ = self.engine.commit(txn);
            out
        }
    }

    fn enum_labels(&self, name: &str) -> Result<Option<Vec<String>>, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::lookup_enum(self.engine, txn, name)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::lookup_enum(self.engine, txn, name);
            let _ = self.engine.commit(txn);
            out
        }
    }

    fn type_schema(&self, key: &str) -> Result<Option<String>, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::type_schema(self.engine, txn, key)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::type_schema(self.engine, txn, key);
            let _ = self.engine.commit(txn);
            out
        }
    }

    fn has_instead_of_trigger(
        &self,
        name: &str,
        event: nusadb_sql::ast::TriggerEvent,
    ) -> Result<bool, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            nusadb_sql::view_has_instead_of_trigger(self.engine, txn, name, event)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let out = nusadb_sql::view_has_instead_of_trigger(self.engine, txn, name, event);
            let _ = self.engine.commit(txn);
            out
        }
    }

    fn lookup_view(&self, name: &str) -> Result<Option<String>, nusadb_sql::Error> {
        // The view catalog is a regular table. Reuse the session's open transaction when there is
        // one so a view created earlier in the same explicit transaction is visible; otherwise read
        // in a throwaway transaction (each prior DDL committed in auto-commit).
        if let Some(txn) = self.txn {
            nusadb_sql::lookup_view_definition(self.engine, txn, name)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let result = nusadb_sql::lookup_view_definition(self.engine, txn, name);
            let _ = self.engine.commit(txn);
            result
        }
    }

    fn lookup_view_columns(&self, name: &str) -> Result<Vec<String>, nusadb_sql::Error> {
        // Explicit `CREATE VIEW name (cols)` list. Same transaction handling as `lookup_view` so a
        // view created earlier in the same explicit transaction is visible.
        if let Some(txn) = self.txn {
            nusadb_sql::lookup_view_columns(self.engine, txn, name)
        } else {
            let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
            let result = nusadb_sql::lookup_view_columns(self.engine, txn, name);
            let _ = self.engine.commit(txn);
            result
        }
    }
}

impl sqllogictest::DB for SltConnection {
    type Error = nusadb_sql::Error;
    type ColumnType = DefaultColumnType;

    fn run(&mut self, sql: &str) -> Result<DBOutput<Self::ColumnType>, Self::Error> {
        let stmt = parse(sql)?;
        // Resolve schema under the session's open transaction (if any) so DDL done earlier in the
        // same explicit `BEGIN ...` block is visible to later statements, matching the wire
        // server's `EngineCatalog`.
        let catalog = SltCatalog {
            engine: self.engine,
            txn: self.session.current_txn(),
            search_path: self.session.search_path(),
            timezone: self.session.session_timezone(),
        };
        let logical = analyze(stmt, &catalog)?;
        let physical = plan(logical);
        let result = self.session.execute(physical)?;
        Ok(to_slt_output(result))
    }

    fn engine_name(&self) -> &'static str {
        "nusadb"
    }
}

/// Map our [`ExecutionResult`] into `sqllogictest`'s [`DBOutput`].
///
/// Non-row statements report their affected-row count (or 0 for DDL /
/// transaction control). Row statements format every [`Value`] as the canonical
/// `sqllogictest` text: NULL → `"NULL"`, bool → `0`/`1`, float → `{:.3}`.
fn to_slt_output(result: ExecutionResult) -> DBOutput<DefaultColumnType> {
    match result {
        ExecutionResult::Created(_)
        | ExecutionResult::Dropped
        | ExecutionResult::ViewCreated
        | ExecutionResult::ViewDropped
        | ExecutionResult::MaterializedViewDropped
        | ExecutionResult::PolicyCreated
        | ExecutionResult::PolicyDropped
        | ExecutionResult::PolicyAltered
        | ExecutionResult::TypeCreated
        | ExecutionResult::TypeDropped
        | ExecutionResult::DomainCreated
        | ExecutionResult::DomainDropped
        | ExecutionResult::Altered
        | ExecutionResult::Granted
        | ExecutionResult::Revoked
        | ExecutionResult::RoleCreated
        | ExecutionResult::RoleDropped
        | ExecutionResult::RoleAltered
        | ExecutionResult::RoleSet(_)
        | ExecutionResult::Analyzed { .. }
        | ExecutionResult::AnalyzedAll { .. }
        | ExecutionResult::Commented
        | ExecutionResult::ViewAltered
        | ExecutionResult::SchemaCreated
        | ExecutionResult::SchemaDropped
        | ExecutionResult::DatabaseCreated
        | ExecutionResult::DatabaseAltered
        | ExecutionResult::DatabaseDropped
        | ExecutionResult::ExtensionCreated
        | ExecutionResult::SequenceCreated
        | ExecutionResult::SequenceAltered
        | ExecutionResult::OwnerChanged(_)
        | ExecutionResult::RelationRenamed(_)
        | ExecutionResult::SequenceDropped
        | ExecutionResult::IndexCreated
        | ExecutionResult::IndexDropped
        | ExecutionResult::TriggerCreated
        | ExecutionResult::TriggerDropped
        | ExecutionResult::TriggerAltered
        | ExecutionResult::ProcedureCreated
        | ExecutionResult::ProcedureDropped
        | ExecutionResult::ProcedureCalled
        | ExecutionResult::FunctionCreated
        | ExecutionResult::FunctionDropped
        | ExecutionResult::TransactionBegun
        | ExecutionResult::TransactionCommitted
        | ExecutionResult::TransactionRolledBack
        | ExecutionResult::TransactionPrepared
        | ExecutionResult::PreparedCommitted
        | ExecutionResult::PreparedRolledBack
        | ExecutionResult::TransactionCharacteristicsSet
        | ExecutionResult::SavepointCreated
        | ExecutionResult::RolledBackToSavepoint
        | ExecutionResult::SavepointReleased
        | ExecutionResult::ConstraintsSet
        | ExecutionResult::TableLocked
        | ExecutionResult::Prepared
        | ExecutionResult::Deallocated
        | ExecutionResult::CursorDeclared
        | ExecutionResult::CursorClosed
        | ExecutionResult::Reindexed
        | ExecutionResult::Clustered
        | ExecutionResult::CheckpointDone
        | ExecutionResult::MaterializedViewCreated
        | ExecutionResult::VariableSet
        | ExecutionResult::Truncated => DBOutput::StatementComplete(0),
        ExecutionResult::Inserted(n)
        | ExecutionResult::Updated(n)
        | ExecutionResult::Deleted(n)
        | ExecutionResult::Merged(n)
        | ExecutionResult::MaterializedViewRefreshed(n)
        | ExecutionResult::CursorMoved(n)
        | ExecutionResult::Vacuumed(n) => DBOutput::StatementComplete(n as u64),
        ExecutionResult::Rows { rows, .. } => {
            let types = rows
                .first()
                .map_or_else(Vec::new, |row| row.iter().map(infer_column_type).collect());
            let rows = rows
                .into_iter()
                .map(|row| row.iter().map(format_value).collect())
                .collect();
            DBOutput::Rows { types, rows }
        },
    }
}

const fn infer_column_type(v: &Value) -> DefaultColumnType {
    match v {
        Value::Int(_) | Value::Bool(_) => DefaultColumnType::Integer,
        Value::Float(_) => DefaultColumnType::FloatingPoint,
        // Text, temporal, UUID, NUMERIC, JSON, INTERVAL, and arrays all render as text.
        Value::Text(_)
        | Value::Date(_)
        | Value::Time(_)
        | Value::TimeTz(_)
        | Value::Timestamp(_)
        | Value::TimestampTz(_)
        | Value::Uuid(_)
        | Value::Macaddr(_)
        | Value::Macaddr8(_)
        | Value::Inet(_)
        | Value::Bit(_)
        | Value::Range(_)
        | Value::Numeric(_)
        | Value::Json(_)
        | Value::JsonText(_)
        | Value::Interval(_)
        | Value::Array(_)
        | Value::Vector(_)
        | Value::Geometry(_)
        | Value::Tsvector(_)
        | Value::Tsquery(_)
        | Value::Xml(_)
        | Value::Enum { .. }
        | Value::Bytes(_) => DefaultColumnType::Text,
        Value::Null => DefaultColumnType::Any,
    }
}

fn format_value(v: &Value) -> String {
    use nusadb_sql::temporal;
    match v {
        Value::Null => "NULL".to_owned(),
        Value::Bool(true) => "1".to_owned(),
        Value::Bool(false) => "0".to_owned(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => format!("{f:.3}"),
        Value::Text(s) if s.is_empty() => "(empty)".to_owned(),
        // Full-text values render as their stored canonical text, like plain text; a `json` value
        // as the text it was given.
        Value::Text(s)
        | Value::Tsvector(s)
        | Value::Tsquery(s)
        | Value::Xml(s)
        | Value::JsonText(s) => s.clone(),
        // An enum renders as its label.
        Value::Enum { label, .. } => label.clone(),
        // JSON renders in the spaced display form (`{"a": 1}`), matching standard jsonb output.
        Value::Json(s) => nusadb_sql::json::display_form(s),
        // Temporal + UUID in canonical text form.
        Value::Date(d) => temporal::format_date(*d),
        Value::Time(t) => temporal::format_time(*t),
        Value::Timestamp(t) => temporal::format_timestamp(*t),
        // An instant renders on the session-local wall clock (`+00` under the default UTC),
        // matching the engine's own display path.
        Value::TimestampTz(t) => {
            temporal::format_timestamptz_at(*t, nusadb_sql::statement_tz_offset_secs())
        },
        Value::TimeTz(t) => temporal::format_timetz(*t),
        Value::Uuid(u) => temporal::format_uuid(u),
        Value::Macaddr(m) => nusadb_sql::macaddr::format(*m),
        Value::Macaddr8(m) => nusadb_sql::macaddr8::format(*m),
        Value::Geometry(g) => nusadb_sql::geometry::format(g),
        Value::Inet(a) => a.format(),
        Value::Bit(b) => nusadb_sql::bit::format(b),
        Value::Range(r) => r.format(),
        Value::Numeric(d) => d.format(),
        Value::Interval(iv) => iv.format(),
        Value::Array(items) => nusadb_sql::display::array_text(items),
        Value::Vector(v) => nusadb_sql::vector::format(v),
        Value::Bytes(b) => nusadb_sql::display::bytea_hex(b),
    }
}

/// Run one `.slt` file with a fresh engine. Each file owns its own scenario;
/// failures panic with the file/line where the comparison broke.
fn run_slt(path: &str) {
    let mut runner = Runner::new(|| async { Ok::<_, nusadb_sql::Error>(SltConnection::new()) });
    runner.run_file(path).expect("sqllogictest scenario failed");
}

// === The corpus =============================================================
//
// One `#[test]` per `.slt` so a failure points straight at the file. As
// coverage grows, add a new file under `tests/slt/<priority>/` and a new
// `#[test]` line here.

#[test]
fn slt_p2_not_null_entry_points() {
    run_slt("tests/slt/p2_dml/not_null_entry_points.slt");
}

#[test]
fn slt_p12_deferrable_constraints() {
    run_slt("tests/slt/p12_txn/deferrable_constraints.slt");
}

#[test]
fn slt_p1_exclude_overlap() {
    run_slt("tests/slt/p1_ddl/exclude_overlap.slt");
}

#[test]
fn slt_p1_create_drop() {
    run_slt("tests/slt/p1_ddl/create_drop.slt");
}

#[test]
fn slt_p1_constraint_indexes() {
    run_slt("tests/slt/p1_ddl/constraint_indexes.slt");
}

#[test]
fn slt_p1_index_default_names() {
    run_slt("tests/slt/p1_ddl/index_default_names.slt");
}

#[test]
fn slt_p1_session_guc() {
    run_slt("tests/slt/p1_ddl/session_guc.slt");
}

#[test]
fn slt_p1_create_like_including() {
    run_slt("tests/slt/p1_ddl/create_like_including.slt");
}

#[test]
fn slt_p1_surface_gaps_batch() {
    run_slt("tests/slt/p1_ddl/surface_gaps_batch.slt");
}

#[test]
fn slt_p1_partition_update_key_guard() {
    run_slt("tests/slt/p1_ddl/partition_update_key_guard.slt");
}

#[test]
fn slt_p2_upsert_nulls_not_distinct() {
    run_slt("tests/slt/p2_dml/upsert_nulls_not_distinct.slt");
}

#[test]
fn slt_p1_partition_constraint_names() {
    run_slt("tests/slt/p1_ddl/partition_constraint_names.slt");
}

#[test]
fn slt_p1_partition_indexes() {
    run_slt("tests/slt/p1_ddl/partition_indexes.slt");
}

#[test]
fn slt_p1_partition_upsert() {
    run_slt("tests/slt/p1_ddl/partition_upsert.slt");
}

#[test]
fn slt_p1_partition_triggers() {
    run_slt("tests/slt/p1_ddl/partition_triggers.slt");
}

#[test]
fn slt_p1_partition_global_unique() {
    run_slt("tests/slt/p1_ddl/partition_global_unique.slt");
}

#[test]
fn slt_p1_partition_constraints() {
    run_slt("tests/slt/p1_ddl/partition_constraints.slt");
}

#[test]
fn slt_p1_trigger_functions() {
    run_slt("tests/slt/p1_ddl/trigger_functions.slt");
}

#[test]
fn slt_p1_trigger_null_row_refs() {
    run_slt("tests/slt/p1_ddl/trigger_null_row_refs.slt");
}

#[test]
fn slt_p1_partition_column_defaults() {
    run_slt("tests/slt/p1_ddl/partition_column_defaults.slt");
}

#[test]
fn slt_p1_partition_alter_columns() {
    run_slt("tests/slt/p1_ddl/partition_alter_columns.slt");
}

#[test]
fn slt_p1_drop_cascade() {
    run_slt("tests/slt/p1_ddl/drop_cascade.slt");
}

#[test]
fn slt_p1_truncate_cascade() {
    run_slt("tests/slt/p1_ddl/truncate_cascade.slt");
}

#[test]
fn slt_p1_truncate_fast() {
    run_slt("tests/slt/p1_ddl/truncate_fast.slt");
}

#[test]
fn slt_p1_create_table_as() {
    run_slt("tests/slt/p1_ddl/create_table_as.slt");
}

#[test]
fn slt_p1_schema_qualified() {
    run_slt("tests/slt/p1_ddl/schema_qualified.slt");
}

#[test]
fn slt_p1_setval_is_called() {
    run_slt("tests/slt/p1_ddl/setval_is_called.slt");
}

#[test]
fn slt_p1_index_names_per_schema() {
    run_slt("tests/slt/p1_ddl/index_names_per_schema.slt");
}

#[test]
fn slt_p1_constraint_names_per_schema() {
    run_slt("tests/slt/p1_ddl/constraint_names_per_schema.slt");
}

#[test]
fn slt_p1_rename_column_guard() {
    run_slt("tests/slt/p1_ddl/rename_column_guard.slt");
}

#[test]
fn slt_p1_drop_column_dependents() {
    run_slt("tests/slt/p1_ddl/drop_column_dependents.slt");
}

#[test]
fn slt_p1_fk_cross_schema() {
    run_slt("tests/slt/p1_ddl/fk_cross_schema.slt");
}

#[test]
fn slt_p1_unique_nulls_not_distinct() {
    run_slt("tests/slt/p1_ddl/unique_nulls_not_distinct.slt");
}

#[test]
fn slt_p1_unique_index_nulls_distinct() {
    run_slt("tests/slt/p1_ddl/unique_index_nulls_distinct.slt");
}

#[test]
fn slt_p1_inheritance() {
    run_slt("tests/slt/p1_ddl/inheritance.slt");
}

#[test]
fn slt_p1_partition_range() {
    run_slt("tests/slt/p1_ddl/partition_range.slt");
}

#[test]
fn slt_p1_partition_minmax() {
    run_slt("tests/slt/p1_ddl/partition_minmax.slt");
}

#[test]
fn slt_p1_partition_expr_key() {
    run_slt("tests/slt/p1_ddl/partition_expr_key.slt");
}

#[test]
fn slt_p1_index_type_coercion() {
    run_slt("tests/slt/p1_ddl/index_type_coercion.slt");
}

#[test]
fn slt_p1_partition_list_hash() {
    run_slt("tests/slt/p1_ddl/partition_list_hash.slt");
}

#[test]
fn slt_p1_partition_prune() {
    run_slt("tests/slt/p1_ddl/partition_prune.slt");
}

#[test]
fn slt_p1_partition_attach_detach() {
    run_slt("tests/slt/p1_ddl/partition_attach_detach.slt");
}

#[test]
fn slt_p1_partition_default() {
    run_slt("tests/slt/p1_ddl/partition_default.slt");
}

#[test]
fn slt_p1_partition_multicolumn() {
    run_slt("tests/slt/p1_ddl/partition_multicolumn.slt");
}

#[test]
fn slt_p1_partition_subpartition() {
    run_slt("tests/slt/p1_ddl/partition_subpartition.slt");
}

#[test]
fn slt_p1_inheritance_schema() {
    run_slt("tests/slt/p1_ddl/inheritance_schema.slt");
}

#[test]
fn slt_p1_exclude_constraint() {
    run_slt("tests/slt/p1_ddl/exclude_constraint.slt");
}

#[test]
fn slt_p1_information_schema_extra() {
    run_slt("tests/slt/p1_ddl/information_schema_extra.slt");
}

#[test]
fn slt_p1_comment_on() {
    run_slt("tests/slt/p1_ddl/comment_on.slt");
}

#[test]
fn slt_p1_drop_schema_cascade() {
    run_slt("tests/slt/p1_ddl/drop_schema_cascade.slt");
}

#[test]
fn slt_p1_information_schema() {
    run_slt("tests/slt/p1_ddl/information_schema.slt");
}

#[test]
fn slt_p1_information_schema_constraints() {
    run_slt("tests/slt/p1_ddl/information_schema_constraints.slt");
}

#[test]
fn slt_p1_varchar_length() {
    run_slt("tests/slt/p1_ddl/varchar_length.slt");
}

#[test]
fn slt_p1_int_range() {
    run_slt("tests/slt/p1_ddl/int_range.slt");
}

#[test]
fn slt_p1_real_jsonb_fidelity() {
    run_slt("tests/slt/p1_ddl/real_jsonb_fidelity.slt");
}

#[test]
fn slt_p2_insert_select() {
    run_slt("tests/slt/p2_dml/insert_select.slt");
}

#[test]
fn slt_p2_update_delete() {
    run_slt("tests/slt/p2_dml/update_delete.slt");
}

#[test]
fn slt_p2_update_grows_row_in_small_table() {
    run_slt("tests/slt/p2_dml/update_grows_row_in_small_table.slt");
}

#[test]
fn slt_p2_upsert() {
    run_slt("tests/slt/p2_dml/upsert.slt");
}

#[test]
fn slt_p10_bigint_text_literals() {
    run_slt("tests/slt/p10_types/bigint_text_literals.slt");
}

#[test]
fn slt_p10_text_literal_operands() {
    run_slt("tests/slt/p10_types/text_literal_operands.slt");
}

#[test]
fn slt_p10_numeric_text_literals() {
    run_slt("tests/slt/p10_types/numeric_text_literals.slt");
}

#[test]
fn slt_p2_upsert_parameters() {
    run_slt("tests/slt/p2_dml/upsert_parameters.slt");
}

#[test]
fn slt_p2_upsert_referenced_keys() {
    run_slt("tests/slt/p2_dml/upsert_referenced_keys.slt");
}

#[test]
fn slt_p2_upsert_conflict_lookup() {
    run_slt("tests/slt/p2_dml/upsert_conflict_lookup.slt");
}

#[test]
fn slt_p2_fk_parent_lookup() {
    run_slt("tests/slt/p2_dml/fk_parent_lookup.slt");
}

#[test]
fn slt_p5_cursor_set_operations() {
    run_slt("tests/slt/p5_advanced/cursor_set_operations.slt");
}

#[test]
fn slt_p2_insert_alias() {
    run_slt("tests/slt/p2_dml/insert_alias.slt");
}

#[test]
fn slt_p3_limit_parameters() {
    run_slt("tests/slt/p3_filter/limit_parameters.slt");
}

#[test]
fn slt_p2_implicit_coercion() {
    run_slt("tests/slt/p2_dml/implicit_coercion.slt");
}

#[test]
fn slt_p2_returning_scale() {
    run_slt("tests/slt/p2_dml/returning_scale.slt");
}

#[test]
fn slt_p3_where_orderby_limit() {
    run_slt("tests/slt/p3_filter/where_orderby_limit.slt");
}

#[test]
fn slt_p3_between_symmetric() {
    run_slt("tests/slt/p3_filter/between_symmetric.slt");
}

#[test]
fn slt_p3_null_handling() {
    run_slt("tests/slt/p3_filter/null_handling.slt");
}

#[test]
fn slt_p3_is_predicates() {
    run_slt("tests/slt/p3_filter/is_predicates.slt");
}

#[test]
fn slt_p3_quantified() {
    run_slt("tests/slt/p3_filter/quantified.slt");
}

#[test]
fn slt_p3_distinct_on() {
    run_slt("tests/slt/p3_filter/distinct_on.slt");
}

#[test]
fn slt_p3_nulls_ordering() {
    run_slt("tests/slt/p3_filter/nulls_ordering.slt");
}

#[test]
fn slt_p3_row_predicates() {
    run_slt("tests/slt/p3_filter/row_predicates.slt");
}

#[test]
fn slt_p4_scalar_aggregate() {
    run_slt("tests/slt/p4_join_agg/scalar_aggregate.slt");
}

#[test]
fn slt_p4_stat_aggregates() {
    run_slt("tests/slt/p4_join_agg/stat_aggregates.slt");
}

#[test]
fn slt_p4_group_by_having() {
    run_slt("tests/slt/p4_join_agg/group_by_having.slt");
}

#[test]
fn slt_p4_grouping_sets() {
    run_slt("tests/slt/p4_join_agg/grouping_sets.slt");
}

#[test]
fn slt_p4_aggregate_modifiers() {
    run_slt("tests/slt/p4_join_agg/aggregate_modifiers.slt");
}

#[test]
fn slt_p4_join() {
    run_slt("tests/slt/p4_join_agg/join.slt");
}

#[test]
fn slt_p4_qualified_wildcard() {
    run_slt("tests/slt/p4_join_agg/qualified_wildcard.slt");
}

#[test]
fn slt_p4_sum_bigint_precision() {
    run_slt("tests/slt/p4_join_agg/sum_bigint_precision.slt");
}

#[test]
fn slt_p5_alter_table() {
    run_slt("tests/slt/p5_advanced/alter_table.slt");
}

#[test]
fn slt_p5_cursors() {
    run_slt("tests/slt/p5_advanced/cursors.slt");
}

#[test]
fn slt_p5_column_default() {
    run_slt("tests/slt/p5_advanced/column_default.slt");
}

#[test]
fn slt_p5_generated_columns() {
    run_slt("tests/slt/p5_advanced/generated_columns.slt");
}

#[test]
fn slt_p5_serial() {
    run_slt("tests/slt/p5_advanced/serial.slt");
}

#[test]
fn slt_p5_sequences() {
    run_slt("tests/slt/p5_advanced/sequences.slt");
}

#[test]
fn slt_p5_sequence_column_defaults() {
    run_slt("tests/slt/p5_advanced/sequence_column_defaults.slt");
}

#[test]
fn slt_p5_hot_update() {
    run_slt("tests/slt/p5_advanced/hot_update.slt");
}

#[test]
fn slt_p5_update_from() {
    run_slt("tests/slt/p5_advanced/update_from.slt");
}

#[test]
fn slt_p5_delete_using() {
    run_slt("tests/slt/p5_advanced/delete_using.slt");
}

#[test]
fn slt_p5_merge() {
    run_slt("tests/slt/p5_advanced/merge.slt");
}

#[test]
fn slt_p5_window_filter() {
    run_slt("tests/slt/p5_advanced/window_filter.slt");
}

#[test]
fn slt_p5_merge_not_matched_by_source() {
    run_slt("tests/slt/p5_advanced/merge_not_matched_by_source.slt");
}

#[test]
fn slt_p5_analyze() {
    run_slt("tests/slt/p5_advanced/analyze.slt");
}

#[test]
fn slt_p10_temporal_precision() {
    run_slt("tests/slt/p10_types/temporal_precision.slt");
}

#[test]
fn slt_p12_abort() {
    run_slt("tests/slt/p12_txn/abort.slt");
}

#[test]
fn slt_p5_sequence_defaults() {
    run_slt("tests/slt/p5_advanced/sequence_defaults.slt");
}

#[test]
fn slt_p1_fk_set_default() {
    run_slt("tests/slt/p1_ddl/fk_set_default.slt");
}

#[test]
fn slt_p13_function_attributes() {
    run_slt("tests/slt/p13_functions/function_attributes.slt");
}

#[test]
fn slt_p13_length_log_case() {
    run_slt("tests/slt/p13_functions/length_log_case.slt");
}

#[test]
fn slt_p13_to_char_zone() {
    run_slt("tests/slt/p13_functions/to_char_zone.slt");
}

#[test]
fn slt_p10_json_row_values() {
    run_slt("tests/slt/p10_types/json_row_values.slt");
}

#[test]
fn slt_p10_temporal() {
    run_slt("tests/slt/p10_types/temporal.slt");
}

#[test]
fn slt_p10_uuid() {
    run_slt("tests/slt/p10_types/uuid.slt");
}

#[test]
fn slt_p10_macaddr() {
    run_slt("tests/slt/p10_types/macaddr.slt");
}

#[test]
fn slt_p10_macaddr8() {
    run_slt("tests/slt/p10_types/macaddr8.slt");
}

#[test]
fn slt_p10_geometric() {
    run_slt("tests/slt/p10_types/geometric.slt");
}

#[test]
fn slt_p10_inet_cidr() {
    run_slt("tests/slt/p10_types/inet_cidr.slt");
}

#[test]
fn slt_p10_bit() {
    run_slt("tests/slt/p10_types/bit.slt");
}

#[test]
fn slt_p10_range() {
    run_slt("tests/slt/p10_types/range.slt");
}

#[test]
fn slt_p10_bigint_bounds() {
    run_slt("tests/slt/p10_types/bigint_bounds.slt");
}

#[test]
fn slt_p10_numeric() {
    run_slt("tests/slt/p10_types/numeric.slt");
}

#[test]
fn slt_p10_numeric_nan() {
    run_slt("tests/slt/p10_types/numeric_nan.slt");
}

#[test]
fn slt_p10_int_overflow() {
    run_slt("tests/slt/p10_types/int_overflow.slt");
}

#[test]
fn slt_p10_bool_cast() {
    run_slt("tests/slt/p10_types/bool_cast.slt");
}

#[test]
fn slt_p10_row_composite() {
    run_slt("tests/slt/p10_types/row_composite.slt");
}

#[test]
fn slt_p10_composite_nested() {
    run_slt("tests/slt/p10_types/composite_nested.slt");
}

#[test]
fn slt_p10_bit_assignment() {
    run_slt("tests/slt/p10_types/bit_assignment.slt");
}

#[test]
fn slt_p10_enum_cross_type() {
    run_slt("tests/slt/p10_types/enum_cross_type.slt");
}

#[test]
fn slt_p10_session_timezone() {
    run_slt("tests/slt/p10_types/session_timezone.slt");
}

#[test]
fn slt_p10_set_local() {
    run_slt("tests/slt/p10_types/set_local.slt");
}

#[test]
fn slt_p10_dollar_quoted() {
    run_slt("tests/slt/p10_types/dollar_quoted.slt");
}

#[test]
fn slt_p10_json() {
    run_slt("tests/slt/p10_types/json.slt");
}

#[test]
fn slt_p10_json_kept_text() {
    run_slt("tests/slt/p10_types/json_kept_text.slt");
}

#[test]
fn slt_p10_json_read_as_jsonb() {
    run_slt("tests/slt/p10_types/json_read_as_jsonb.slt");
}

#[test]
fn slt_p10_xml() {
    run_slt("tests/slt/p10_types/xml.slt");
}

#[test]
fn slt_p10_array() {
    run_slt("tests/slt/p10_types/array.slt");
}

#[test]
fn slt_p10_interval() {
    run_slt("tests/slt/p10_types/interval.slt");
}

#[test]
fn slt_p11_vector() {
    run_slt("tests/slt/p11_vector/vector.slt");
}

#[test]
fn slt_p11_hybrid_rrf() {
    run_slt("tests/slt/p11_vector/hybrid_rrf.slt");
}

#[test]
fn slt_p11_graphrag() {
    run_slt("tests/slt/p11_vector/graphrag.slt");
}

#[test]
fn slt_p5_encryption() {
    run_slt("tests/slt/p5_advanced/encryption.slt");
}

#[test]
fn slt_p13_string_concat() {
    run_slt("tests/slt/p13_functions/string_concat.slt");
}

#[test]
fn slt_p8_cte_and_subquery() {
    run_slt("tests/slt/p8_cte/cte_and_subquery.slt");
}

#[test]
fn slt_p8_recursive_cte_cycle() {
    run_slt("tests/slt/p8_cte/recursive_cte_cycle.slt");
}

#[test]
fn slt_p8_data_modifying_cte() {
    run_slt("tests/slt/p8_cte/data_modifying_cte.slt");
}

#[test]
fn slt_p10_array_ops() {
    run_slt("tests/slt/p10_types/array_ops.slt");
}

#[test]
fn slt_p10_array_multidim() {
    run_slt("tests/slt/p10_types/array_multidim.slt");
}

#[test]
fn slt_p13_json_set_returning() {
    run_slt("tests/slt/p13_functions/json_set_returning.slt");
}

#[test]
fn slt_p13_json_text_functions() {
    run_slt("tests/slt/p13_functions/json_text_functions.slt");
}

#[test]
fn slt_p14_tpch_subset() {
    run_slt("tests/slt/p14_tpch/tpch_subset.slt");
}

#[test]
fn slt_p6_set_ops() {
    run_slt("tests/slt/p6_setops/set_ops.slt");
}

#[test]
fn slt_p9_window() {
    run_slt("tests/slt/p9_window/window.slt");
}

#[test]
fn slt_p9_window_frames_and_value_functions() {
    run_slt("tests/slt/p9_window/frames_and_value_functions.slt");
}

#[test]
fn slt_p9_window_exclude() {
    run_slt("tests/slt/p9_window/window_exclude.slt");
}

#[test]
fn slt_p11_materialized_view() {
    run_slt("tests/slt/p11_views/materialized.slt");
}

#[test]
fn slt_p11_instead_of_trigger() {
    run_slt("tests/slt/p11_views/instead_of_trigger.slt");
}

#[test]
fn slt_p13_case_expr() {
    run_slt("tests/slt/p13_functions/case_expr.slt");
}

#[test]
fn slt_p13_scalar() {
    run_slt("tests/slt/p13_functions/scalar.slt");
}

#[test]
fn slt_p13_fts() {
    run_slt("tests/slt/p13_functions/fts.slt");
}

#[test]
fn slt_p13_fts_indonesian() {
    run_slt("tests/slt/p13_functions/fts_indonesian.slt");
}

#[test]
fn slt_p11_plain_view() {
    run_slt("tests/slt/p11_views/plain.slt");
}

#[test]
fn slt_p11_view_dependencies() {
    run_slt("tests/slt/p11_views/dependencies.slt");
}

#[test]
fn slt_p11_updatable_view() {
    run_slt("tests/slt/p11_views/updatable.slt");
}

#[test]
fn slt_p12_transactions() {
    run_slt("tests/slt/p12_txn/transactions.slt");
}

#[test]
fn slt_p10_timetz() {
    run_slt("tests/slt/p10_types/timetz.slt");
}

#[test]
fn slt_p10_int_bitwise_widths() {
    run_slt("tests/slt/p10_types/int_bitwise_widths.slt");
}

#[test]
fn slt_p10_interval_scale_aggregate() {
    run_slt("tests/slt/p10_types/interval_scale_aggregate.slt");
}

#[test]
fn slt_p10_untyped_null_operand() {
    run_slt("tests/slt/p10_types/untyped_null_operand.slt");
}

#[test]
fn slt_p10_temporal_unification() {
    run_slt("tests/slt/p10_types/temporal_unification.slt");
}

#[test]
fn slt_p10_temporal_input_forms() {
    run_slt("tests/slt/p10_types/temporal_input_forms.slt");
}

#[test]
fn slt_p10_json_scalar_cast() {
    run_slt("tests/slt/p10_types/json_scalar_cast.slt");
}

#[test]
fn slt_p7_subquery() {
    run_slt("tests/slt/p7_subquery/subquery.slt");
}

#[test]
fn slt_p7_order_by_subquery() {
    run_slt("tests/slt/p7_subquery/order_by_subquery.slt");
}

#[test]
fn slt_p7_update_delete_correlated() {
    run_slt("tests/slt/p7_subquery/update_delete_correlated.slt");
}

#[test]
fn slt_p7_nested_outer_ref() {
    run_slt("tests/slt/p7_subquery/nested_outer_ref.slt");
}

#[test]
fn slt_p7_set_operation_subquery() {
    run_slt("tests/slt/p7_subquery/set_operation_subquery.slt");
}

#[test]
fn slt_p6_setops_null_dup() {
    run_slt("tests/slt/p6_setops/setops_null_dup.slt");
}

#[test]
fn slt_p12_savepoints_nested() {
    run_slt("tests/slt/p12_txn/savepoints_nested.slt");
}

#[test]
fn slt_p12_ddl_in_transaction() {
    run_slt("tests/slt/p12_txn/ddl_in_transaction.slt");
}

#[test]
fn slt_p12_for_update() {
    run_slt("tests/slt/p12_txn/for_update.slt");
}

#[test]
fn slt_p12_isolation_levels() {
    run_slt("tests/slt/p12_txn/isolation_levels.slt");
}

#[test]
fn slt_p12_savepoint_errors() {
    run_slt("tests/slt/p12_txn/savepoint_errors.slt");
}

#[test]
fn slt_p12_two_phase() {
    run_slt("tests/slt/p12_txn/two_phase.slt");
}

#[test]
fn slt_p12_advisory_locks() {
    run_slt("tests/slt/p12_txn/advisory_locks.slt");
}

#[test]
fn slt_p13_math() {
    run_slt("tests/slt/p13_functions/math.slt");
}

#[test]
fn slt_p13_date_time() {
    run_slt("tests/slt/p13_functions/date_time.slt");
}

#[test]
fn slt_p13_string_extra() {
    run_slt("tests/slt/p13_functions/string_extra.slt");
}

#[test]
fn slt_p13_pattern_match() {
    run_slt("tests/slt/p13_functions/pattern_match.slt");
}

#[test]
fn slt_p13_uuid_gen() {
    run_slt("tests/slt/p13_functions/uuid_gen.slt");
}

#[test]
fn slt_p13_uuidv7() {
    run_slt("tests/slt/p13_functions/uuidv7.slt");
}

#[test]
fn slt_p13_system() {
    run_slt("tests/slt/p13_functions/system.slt");
}

#[test]
fn slt_p13_transaction_clock() {
    run_slt("tests/slt/p13_functions/transaction_clock.slt");
}

#[test]
fn slt_p1_volatility() {
    run_slt("tests/slt/p1_ddl/volatility.slt");
}

#[test]
fn slt_p10_datetime_overflow() {
    run_slt("tests/slt/p10_types/datetime_overflow.slt");
}

#[test]
fn slt_p1_add_column_generated() {
    run_slt("tests/slt/p1_ddl/add_column_generated.slt");
}

#[test]
fn slt_p1_fk_set_null_columns() {
    run_slt("tests/slt/p1_ddl/fk_set_null_columns.slt");
}

#[test]
fn slt_p5_nusascript_select_into() {
    run_slt("tests/slt/p5_advanced/nusascript_select_into.slt");
}

#[test]
fn slt_p1_index_key_types() {
    run_slt("tests/slt/p1_ddl/index_key_types.slt");
}

#[test]
fn slt_p2_not_null_before_trigger() {
    run_slt("tests/slt/p2_dml/not_null_before_trigger.slt");
}

#[test]
fn slt_p2_insert_select_null() {
    run_slt("tests/slt/p2_dml/insert_select_null.slt");
}

#[test]
fn slt_p10_array_element_widths() {
    run_slt("tests/slt/p10_types/array_element_widths.slt");
}

#[test]
fn slt_p10_array_element_storage() {
    run_slt("tests/slt/p10_types/array_element_storage.slt");
}

#[test]
fn slt_p1_trigger_typed_row_refs() {
    run_slt("tests/slt/p1_ddl/trigger_typed_row_refs.slt");
}

#[test]
fn slt_p5_generated_from_string_types() {
    run_slt("tests/slt/p5_advanced/generated_from_string_types.slt");
}

#[test]
fn slt_p5_sequence_limits() {
    run_slt("tests/slt/p5_advanced/sequence_limits.slt");
}

#[test]
fn slt_p12_routine_transaction_control() {
    run_slt("tests/slt/p12_txn/routine_transaction_control.slt");
}

#[test]
fn slt_p10_numeric_field_overflow() {
    run_slt("tests/slt/p10_types/numeric_field_overflow.slt");
}

#[test]
fn slt_p10_json_array_literal_operands() {
    run_slt("tests/slt/p10_types/json_array_literal_operands.slt");
}

#[test]
fn slt_p13_real_function_results() {
    run_slt("tests/slt/p13_functions/real_function_results.slt");
}

#[test]
fn slt_p3_partial_index_scan() {
    run_slt("tests/slt/p3_filter/partial_index_scan.slt");
}

#[test]
fn slt_p3_partial_index_ddl() {
    run_slt("tests/slt/p3_filter/partial_index_ddl.slt");
}

#[test]
fn slt_p3_ordered_range_bounds() {
    run_slt("tests/slt/p3_filter/ordered_range_bounds.slt");
}

#[test]
fn slt_p3_in_list_set() {
    run_slt("tests/slt/p3_filter/in_list_set.slt");
}

#[test]
fn slt_p3_bytea_keys() {
    run_slt("tests/slt/p3_filter/bytea_keys.slt");
}

#[test]
fn slt_p3_folded_function_bounds() {
    run_slt("tests/slt/p3_filter/folded_function_bounds.slt");
}

#[test]
fn slt_p2_dml_index_ranges() {
    run_slt("tests/slt/p2_dml/dml_index_ranges.slt");
}

#[test]
fn slt_p1_index_word_column_names() {
    run_slt("tests/slt/p1_ddl/index_word_column_names.slt");
}

#[test]
fn slt_p13_raise_using() {
    run_slt("tests/slt/p13_functions/raise_using.slt");
}

#[test]
fn slt_p10_array_concat_null() {
    run_slt("tests/slt/p10_types/array_concat_null.slt");
}
