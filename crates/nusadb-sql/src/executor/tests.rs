use std::collections::HashMap;
use std::sync::Mutex;

use nusadb_core::engine::{Constraint, ConstraintKind};
use nusadb_core::{
    ColumnType, Error as CoreError, IsolationLevel, PageId, Result as CoreResult, SharedTuple,
    SlotIdx, StorageEngine, TableDef, TableId, TableSchema, Tid, TupleScan, TxnId,
};

use super::{
    ExecutionResult, Row, describe_column_types, describe_columns, execute, execute_in_txn,
};
use crate::analyzer::{Catalog, analyze};
use crate::ast::Value;
use crate::error::Error;
use crate::parser::parse;
use crate::planner::plan;

// --- In-memory mock StorageEngine ----------------------------------

struct MockEngine {
    state: Mutex<MockState>,
}

struct MockState {
    next_table_id: u64,
    next_txn_id: u64,
    next_slot: u16,
    tables_by_id: HashMap<TableId, MockTable>,
    tables_by_name: HashMap<String, TableId>,
    /// How many times [`StorageEngine::begin_statement`] has been called — lets a test assert the
    /// per-statement snapshot refresh actually fires at the execution choke-point.
    begin_statements: u64,
    /// When set, `commit` fails with `FsyncFailed` (simulating a group-fsync error at the
    /// durability point) so the rollback-on-commit-failure path is testable.
    fail_commit: bool,
    /// Number of `rollback` calls the engine has seen — a leak test asserts the SQL layer rolls a
    /// failed commit back instead of stranding the transaction.
    rollback_count: u32,
    /// What `lock_row_current` reports per row: a [`LockedRow`] outcome, or `None` for a lock
    /// another transaction holds. Rows not listed are unchanged.
    lock_outcomes: HashMap<Tid, Option<nusadb_core::engine::LockedRow>>,
    /// The isolation level `txn_isolation` reports (the engine default when unset).
    isolation: Option<IsolationLevel>,
    /// How many scans each table has had, so a test can count the catalog reads of a statement.
    scans: HashMap<TableId, u32>,
    /// What the statistics sweep sees.
    sweep: SweepKnobs,
}

/// What [`MockEngine`] tells the statistics sweep; the defaults list and churn nothing.
#[derive(Default)]
struct SweepKnobs {
    /// When set, every table reports this much churn and is listed, so the sweep finds it stale.
    churn: u64,
    /// What `admission_paused` reports: the engine holding new transactions back.
    paused: bool,
    /// When set, `begin` starts holding new transactions back, as a checkpoint that comes
    /// while the transaction runs.
    pause_on_begin: bool,
    /// When set, `lookup_table_by_id_as_of` finds no table, as after a drop that committed
    /// between two transactions.
    tables_gone_by_id: bool,
}

struct MockTable {
    schema: TableSchema,
    rows: Vec<(Tid, Vec<u8>)>,
    stats: Option<nusadb_core::TableStats>,
    /// `CHECK` constraints (incl. the synthetic type-bound ones), so CREATE TABLE with a check
    /// succeeds and the predicate is enforced on write — mirroring the production engine.
    checks: Vec<Constraint>,
}

impl MockEngine {
    fn new() -> Self {
        Self {
            state: Mutex::new(MockState {
                next_table_id: 1,
                next_txn_id: 1,
                next_slot: 1,
                tables_by_id: HashMap::new(),
                tables_by_name: HashMap::new(),
                begin_statements: 0,
                fail_commit: false,
                rollback_count: 0,
                lock_outcomes: HashMap::new(),
                isolation: None,
                scans: HashMap::new(),
                sweep: SweepKnobs::default(),
            }),
        }
    }

    /// Make every subsequent `commit` fail (as a group-fsync error would), so a test can seed data
    /// with working commits first and then drive a commit-failure and read
    /// [`rollback_count`](Self::rollback_count).
    fn set_failing_commit(&self, fail: bool) {
        self.state.lock().unwrap().fail_commit = fail;
    }

    /// How many scans the table `name` has had.
    fn scans_of(&self, name: &str) -> u32 {
        let s = self.state.lock().unwrap();
        s.tables_by_name
            .get(name)
            .and_then(|id| s.scans.get(id))
            .copied()
            .unwrap_or(0)
    }

    /// How many times `rollback` has been called on the engine.
    fn rollback_count(&self) -> u32 {
        self.state.lock().unwrap().rollback_count
    }
}

impl StorageEngine for MockEngine {
    fn begin(&self, _level: IsolationLevel) -> CoreResult<TxnId> {
        let mut s = self.state.lock().unwrap();
        let id = TxnId(s.next_txn_id);
        s.next_txn_id += 1;
        if s.sweep.pause_on_begin {
            s.sweep.paused = true;
        }
        Ok(id)
    }
    fn admission_paused(&self) -> bool {
        self.state.lock().unwrap().sweep.paused
    }
    fn list_tables(&self) -> CoreResult<Vec<String>> {
        let s = self.state.lock().unwrap();
        if s.sweep.churn == 0 {
            return Ok(Vec::new());
        }
        // The user's tables only: the catalog tables the mock keeps stay out of the sweep.
        let mut names: Vec<String> = s
            .tables_by_name
            .keys()
            .filter(|name| !name.starts_with("nusadb_"))
            .cloned()
            .collect();
        names.sort();
        Ok(names)
    }
    fn churn_since_analyze(&self, _table: TableId) -> CoreResult<u64> {
        Ok(self.state.lock().unwrap().sweep.churn)
    }
    fn lookup_table_by_id_as_of(
        &self,
        _txn: TxnId,
        table: TableId,
    ) -> CoreResult<Option<TableSchema>> {
        let s = self.state.lock().unwrap();
        if s.sweep.tables_gone_by_id {
            return Ok(None);
        }
        Ok(s.tables_by_id.get(&table).map(|t| t.schema.clone()))
    }
    fn lock_row_current(
        &self,
        txn: TxnId,
        _table: TableId,
        tid: Tid,
        _mode: nusadb_core::engine::RowLockMode,
    ) -> CoreResult<nusadb_core::engine::LockedRow> {
        match self.state.lock().unwrap().lock_outcomes.get(&tid) {
            Some(Some(outcome)) => Ok(outcome.clone()),
            Some(None) => Err(CoreError::SerializationConflict { txn }),
            None => Ok(nusadb_core::engine::LockedRow::Unchanged),
        }
    }

    fn txn_isolation(&self, _txn: TxnId) -> Option<IsolationLevel> {
        Some(self.state.lock().unwrap().isolation.unwrap_or_default())
    }

    fn begin_statement(&self, _txn: TxnId) -> CoreResult<()> {
        // No MVCC snapshots in this in-memory double: every read already sees latest state. Count
        // the calls so a test can assert the refresh fires at the execution choke-point.
        self.state.lock().unwrap().begin_statements += 1;
        Ok(())
    }
    fn commit(&self, _txn: TxnId) -> CoreResult<()> {
        if self.state.lock().unwrap().fail_commit {
            return Err(CoreError::FsyncFailed(
                "mock commit fsync failed".to_owned(),
            ));
        }
        Ok(())
    }
    fn rollback(&self, _txn: TxnId) -> CoreResult<()> {
        self.state.lock().unwrap().rollback_count += 1;
        Ok(())
    }
    fn savepoint(&self, _txn: TxnId, _name: &str) -> CoreResult<()> {
        Ok(())
    }
    fn rollback_to(&self, _txn: TxnId, _name: &str) -> CoreResult<()> {
        Ok(())
    }

    fn create_table(&self, _txn: TxnId, def: &TableDef) -> CoreResult<TableId> {
        let mut s = self.state.lock().unwrap();
        if s.tables_by_name.contains_key(&def.name) {
            return Err(CoreError::TableExists {
                name: def.name.clone(),
            });
        }
        let id = TableId(s.next_table_id);
        s.next_table_id += 1;
        let schema = TableSchema {
            schema: "public".to_owned(),
            id,
            name: def.name.clone(),
            columns: def.columns.clone(),
        };
        s.tables_by_name.insert(def.name.clone(), id);
        s.tables_by_id.insert(
            id,
            MockTable {
                schema,
                rows: Vec::new(),
                stats: None,
                checks: Vec::new(),
            },
        );
        Ok(id)
    }

    fn drop_table(&self, _txn: TxnId, table: TableId) -> CoreResult<()> {
        let mut s = self.state.lock().unwrap();
        if let Some(t) = s.tables_by_id.remove(&table) {
            s.tables_by_name.remove(&t.schema.name);
        }
        Ok(())
    }

    fn add_check_constraint(
        &self,
        _txn: TxnId,
        table: TableId,
        name: &str,
        expr: &[u8],
    ) -> CoreResult<()> {
        let mut s = self.state.lock().unwrap();
        let Some(t) = s.tables_by_id.get_mut(&table) else {
            return Err(CoreError::TableNotFound {
                name: format!("add_check_constraint: unknown table {table:?}"),
            });
        };
        t.checks.push(Constraint {
            name: name.to_owned(),
            table,
            columns: Vec::new(),
            kind: ConstraintKind::Check,
            index: None,
            expr: Some(expr.to_vec()),
            nulls_not_distinct: false,
        });
        Ok(())
    }

    fn drop_constraint(&self, _txn: TxnId, table: TableId, name: &str) -> CoreResult<()> {
        let mut s = self.state.lock().unwrap();
        if let Some(t) = s.tables_by_id.get_mut(&table) {
            t.checks.retain(|c| c.name != name);
        }
        Ok(())
    }

    fn list_constraints(&self, table: TableId) -> CoreResult<Vec<Constraint>> {
        let s = self.state.lock().unwrap();
        Ok(s.tables_by_id
            .get(&table)
            .map(|t| t.checks.clone())
            .unwrap_or_default())
    }

    fn lookup_table(&self, name: &str) -> CoreResult<Option<TableSchema>> {
        let s = self.state.lock().unwrap();
        Ok(s.tables_by_name
            .get(name)
            .and_then(|id| s.tables_by_id.get(id))
            .map(|t| t.schema.clone()))
    }

    fn insert(&self, _txn: TxnId, table: TableId, tuple: &[u8]) -> CoreResult<Tid> {
        let mut s = self.state.lock().unwrap();
        let slot = s.next_slot;
        s.next_slot += 1;
        let tid = Tid {
            page: PageId(0),
            slot: SlotIdx(slot),
        };
        let t = s
            .tables_by_id
            .get_mut(&table)
            .ok_or_else(|| CoreError::TableNotFound {
                name: format!("{table:?}"),
            })?;
        t.rows.push((tid, tuple.to_vec()));
        Ok(tid)
    }

    fn update(&self, _txn: TxnId, table: TableId, tid: Tid, tuple: &[u8]) -> CoreResult<Tid> {
        let mut s = self.state.lock().unwrap();
        let t = s
            .tables_by_id
            .get_mut(&table)
            .ok_or_else(|| CoreError::TableNotFound {
                name: format!("{table:?}"),
            })?;
        for row in &mut t.rows {
            if row.0 == tid {
                row.1 = tuple.to_vec();
                return Ok(tid);
            }
        }
        Err(CoreError::TableNotFound {
            name: format!("no row at {tid:?}"),
        })
    }

    fn delete(&self, _txn: TxnId, table: TableId, tid: Tid) -> CoreResult<()> {
        let mut s = self.state.lock().unwrap();
        let t = s
            .tables_by_id
            .get_mut(&table)
            .ok_or_else(|| CoreError::TableNotFound {
                name: format!("{table:?}"),
            })?;
        t.rows.retain(|(t, _)| *t != tid);
        Ok(())
    }

    fn scan(&self, _txn: TxnId, table: TableId) -> CoreResult<Box<dyn TupleScan>> {
        let mut s = self.state.lock().unwrap();
        *s.scans.entry(table).or_default() += 1;
        let t = s
            .tables_by_id
            .get(&table)
            .ok_or_else(|| CoreError::TableNotFound {
                name: format!("{table:?}"),
            })?;
        Ok(Box::new(MockScan {
            snapshot: t.rows.clone(),
            pos: 0,
        }))
    }

    fn alter_table(
        &self,
        _txn: TxnId,
        table: TableId,
        op: &nusadb_core::AlterOp,
    ) -> CoreResult<()> {
        use nusadb_core::AlterOp;
        let mut s = self.state.lock().unwrap();
        if let AlterOp::RenameTable { name } = op {
            let old = s.tables_by_id.get(&table).map(|t| t.schema.name.clone());
            if let Some(old) = old {
                s.tables_by_name.remove(&old);
                s.tables_by_name.insert(name.clone(), table);
                if let Some(t) = s.tables_by_id.get_mut(&table) {
                    t.schema.name = name.clone();
                }
            }
            return Ok(());
        }
        let t = s
            .tables_by_id
            .get_mut(&table)
            .ok_or_else(|| CoreError::TableNotFound {
                name: format!("{table:?}"),
            })?;
        match op {
            AlterOp::AddColumn(c) => t.schema.columns.push(c.clone()),
            AlterOp::DropColumn { name } => t.schema.columns.retain(|c| &c.name != name),
            AlterOp::RenameColumn { from, to } => {
                for c in &mut t.schema.columns {
                    if &c.name == from {
                        c.name = to.clone();
                    }
                }
            },
            AlterOp::AlterColumnType { column, ty } => {
                for c in &mut t.schema.columns {
                    if &c.name == column {
                        c.ty = *ty;
                    }
                }
            },
            AlterOp::SetNotNull { column } => {
                for c in &mut t.schema.columns {
                    if &c.name == column {
                        c.nullable = false;
                    }
                }
            },
            AlterOp::DropNotNull { column } => {
                for c in &mut t.schema.columns {
                    if &c.name == column {
                        c.nullable = true;
                    }
                }
            },
            // Handled by the early return above.
            AlterOp::RenameTable { .. } => {},
        }
        Ok(())
    }

    fn row_count(&self, table: TableId) -> CoreResult<u64> {
        let s = self.state.lock().unwrap();
        Ok(s.tables_by_id
            .get(&table)
            .map_or(0, |t| t.rows.len() as u64))
    }

    fn analyze_table(
        &self,
        _txn: TxnId,
        table: TableId,
        stats: &nusadb_core::TableStats,
    ) -> CoreResult<()> {
        let mut s = self.state.lock().unwrap();
        let t = s
            .tables_by_id
            .get_mut(&table)
            .ok_or_else(|| CoreError::TableNotFound {
                name: format!("{table:?}"),
            })?;
        t.stats = Some(stats.clone());
        Ok(())
    }

    fn table_stats(&self, table: TableId) -> CoreResult<Option<nusadb_core::TableStats>> {
        let s = self.state.lock().unwrap();
        Ok(s.tables_by_id.get(&table).and_then(|t| t.stats.clone()))
    }
}

impl Catalog for MockEngine {
    nusadb_test_utils::catalog_answers_as_superuser!(crate);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        StorageEngine::lookup_table(self, name).map_err(Error::from)
    }

    fn table_stats(&self, name: &str) -> Result<Option<nusadb_core::TableStats>, Error> {
        // Mirror the production adapters (wire/e2e): resolve the table by name, then fetch its
        // stored ANALYZE stats. Lets the planner annotate a SELECT with its scanned-row estimate.
        let Some(schema) = StorageEngine::lookup_table(self, name).map_err(Error::from)? else {
            return Ok(None);
        };
        StorageEngine::table_stats(self, schema.id).map_err(Error::from)
    }
}

struct MockScan {
    snapshot: Vec<(Tid, Vec<u8>)>,
    pos: usize,
}

impl TupleScan for MockScan {
    fn try_next(&mut self) -> CoreResult<Option<(Tid, SharedTuple)>> {
        let item = self
            .snapshot
            .get(self.pos)
            .map(|(tid, bytes)| (*tid, SharedTuple::from(bytes.as_slice())));
        if item.is_some() {
            self.pos += 1;
        }
        Ok(item)
    }
}

// --- End-to-end helpers --------------------------------------------

fn run(sql: &str, engine: &MockEngine) -> Result<ExecutionResult, Error> {
    let stmt = parse(sql)?;
    let logical = analyze(stmt, engine)?;
    execute(plan(logical), engine)
}

fn rows_of(result: ExecutionResult) -> (Vec<String>, Vec<Row>) {
    match result {
        ExecutionResult::Rows { columns, rows, .. } => (columns, rows),
        other => panic!("expected Rows, got {other:?}"),
    }
}

fn inserted_count(result: ExecutionResult) -> usize {
    match result {
        ExecutionResult::Inserted(n) => n,
        other => panic!("expected Inserted, got {other:?}"),
    }
}

fn updated_count(result: ExecutionResult) -> usize {
    match result {
        ExecutionResult::Updated(n) => n,
        other => panic!("expected Updated, got {other:?}"),
    }
}

fn deleted_count(result: ExecutionResult) -> usize {
    match result {
        ExecutionResult::Deleted(n) => n,
        other => panic!("expected Deleted, got {other:?}"),
    }
}

fn setup() -> MockEngine {
    let engine = MockEngine::new();
    run(
        "CREATE TABLE users (id INT NOT NULL, name TEXT, age INT, score FLOAT, active BOOL)",
        &engine,
    )
    .unwrap();
    engine
}

// --- Statement snapshot --------------------

#[test]
fn execute_in_txn_refreshes_the_statement_snapshot() {
    // Regression for the reopened: a statement run inside an already-open
    // transaction must refresh the RC/RU statement snapshot at the shared execution choke-point.
    // The extended-query / prepared-statement path reaches the engine only through `execute_in_txn`
    // (via `execute_in_txn_as_with_settings`); an earlier fix that refreshed only on the
    // simple-query call-sites let a prepared `UPDATE` silently skip rows against a stale snapshot.
    // Assert `execute_in_txn` calls `begin_statement` exactly once per statement.
    let engine = setup();
    run("INSERT INTO users VALUES (1, 'a', 30, 1.0, true)", &engine).unwrap();

    let before = engine.state.lock().unwrap().begin_statements;
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let stmt = parse("SELECT * FROM users").unwrap();
    let logical = analyze(stmt, &engine).unwrap();
    execute_in_txn(plan(logical), &engine, txn).unwrap();
    let after = engine.state.lock().unwrap().begin_statements;

    assert_eq!(
        after - before,
        1,
        "execute_in_txn must refresh the statement snapshot exactly once per statement"
    );
}

/// A `CREATE INDEX` whose table is dropped between planning and execution reports the table gone
/// (`42P01`), not an internal error.
#[test]
fn create_index_on_a_table_dropped_after_planning_reports_it_gone() {
    use nusadb_btree::BtreeEngine;

    /// Answers table lookups from the engine, as a superuser.
    struct OverEngine<'a>(&'a BtreeEngine);
    impl Catalog for OverEngine<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            StorageEngine::lookup_table(self.0, name).map_err(Error::from)
        }
    }

    let engine = BtreeEngine::new();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let def = TableDef {
        schema: "public".to_owned(),
        name: "t".to_owned(),
        columns: vec![nusadb_core::engine::ColumnDef {
            name: "a".to_owned(),
            ty: ColumnType::Int,
            nullable: true,
        }],
    };
    let id = engine.create_table(txn, &def).unwrap();
    engine.commit(txn).unwrap();
    let planned = plan(
        analyze(
            parse("CREATE INDEX t_a ON t (a)").unwrap(),
            &OverEngine(&engine),
        )
        .unwrap(),
    );
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    engine.drop_table(txn, id).unwrap();
    engine.commit(txn).unwrap();
    let err = execute(planned, &engine).unwrap_err();
    assert_eq!(err.sqlstate(), "42P01", "got {err}");
}

// --- Commit-failure rollback ---------------

/// Drive one statement through an explicit `Session` (so `BEGIN`/`COMMIT`/`ROLLBACK` and the
/// in-transaction dispatch paths are exercised, unlike the free `execute` used by `run`).
fn session_run(
    session: &mut super::Session,
    engine: &MockEngine,
    sql: &str,
) -> Result<ExecutionResult, Error> {
    let logical = analyze(parse(sql)?, engine)?;
    session.execute(plan(logical))
}

/// A commit that fails at the durability point (group-fsync error) must be
/// rolled back, not stranded. A stranded transaction stays in the engine's active set — pinning the
/// purge horizon forever — and never releases its locks (a permanent 40001 storm on those rows). We
/// drive both the auto-commit path (a bare INSERT) and the explicit `COMMIT` path and assert each
/// surfaces the error AND issues exactly one rollback.
#[test]
fn failed_commit_rolls_back_instead_of_leaking_txn() {
    // Auto-commit path: a bare INSERT begins a one-statement transaction and commits it.
    let engine = setup();
    engine.set_failing_commit(true);
    let err = run("INSERT INTO users VALUES (1, 'a', 1, 1.0, TRUE)", &engine)
        .expect_err("a failed commit must surface the error, not be swallowed");
    assert!(
        matches!(err, Error::Core(CoreError::FsyncFailed(_))),
        "expected the fsync failure to propagate, got {err:?}"
    );
    assert_eq!(
        engine.rollback_count(),
        1,
        "auto-commit must roll a failed commit back exactly once"
    );

    // Explicit COMMIT path: BEGIN … INSERT … COMMIT, where COMMIT is the failing step. The INSERT
    // runs inside the open transaction (no commit yet); only the explicit COMMIT triggers fsync.
    let engine = setup();
    let mut session = super::Session::new(&engine);
    session_run(&mut session, &engine, "BEGIN").unwrap();
    session_run(
        &mut session,
        &engine,
        "INSERT INTO users VALUES (2, 'b', 2, 2.0, TRUE)",
    )
    .unwrap();
    engine.set_failing_commit(true);
    let err = session_run(&mut session, &engine, "COMMIT")
        .expect_err("a failed explicit COMMIT must surface the error");
    assert!(
        matches!(err, Error::Core(CoreError::FsyncFailed(_))),
        "expected the fsync failure to propagate, got {err:?}"
    );
    assert_eq!(
        engine.rollback_count(),
        1,
        "explicit COMMIT must roll a failed commit back exactly once (not strand the txn)"
    );
    // The session must not still hold the transaction: a follow-up COMMIT has nothing to commit.
    let follow_up = session_run(&mut session, &engine, "COMMIT")
        .expect_err("the transaction is over, so a second COMMIT must fail");
    assert!(
        matches!(follow_up, Error::NoActiveTransaction(_)),
        "expected 'COMMIT without an active transaction', got {follow_up:?}"
    );
}

// --- work_mem session tunability ------------------------------------

#[test]
fn parse_work_mem_follows_the_reference_units() {
    for (input, expect) in [
        ("4MB", Some(4 * 1024 * 1024)),
        ("512kB", Some(512 * 1024)),
        ("512KB", Some(512 * 1024)), // unit is case-insensitive
        ("1GB", Some(1024 * 1024 * 1024)),
        ("1TB", Some(1024_usize * 1024 * 1024 * 1024)),
        ("4096", Some(4096 * 1024)), // bare integer = kilobytes (conventional memory-GUC unit)
        (" 4 MB ", Some(4 * 1024 * 1024)),
        ("0", Some(0)), // unlimited, matching --work-mem 0
        ("abc", None),
        ("4XB", None),
        ("-1", None),
        ("1.5MB", None), // fractional values are rejected, not rounded
        ("", None),
        ("999999999999999999TB", None), // overflow
    ] {
        assert_eq!(
            super::parse_work_mem(input),
            expect,
            "parse_work_mem({input:?})"
        );
    }
}

#[test]
fn format_work_mem_renders_the_largest_clean_unit_and_round_trips() {
    for (bytes, text) in [
        (0_usize, "0"),
        (64 * 1024 * 1024, "64MB"),
        (4 * 1024 * 1024, "4MB"),
        (8 * 1024, "8kB"),
        (2 * 1024 * 1024 * 1024, "2GB"),
        (1536 * 1024, "1536kB"), // 1.5 MB is not a whole MB, so it falls to kB
        (500, "500B"),           // not a whole kB
    ] {
        assert_eq!(
            super::format_work_mem(bytes),
            text,
            "format_work_mem({bytes})"
        );
        // A kB/MB/GB rendering (and "0") round-trips back through the SET parser; a bare-byte
        // rendering has no SET unit and parses to None, which is fine — it is never a stored value.
        if let Some(parsed) = super::parse_work_mem(text) {
            assert_eq!(parsed, bytes, "round-trip {text:?}");
        }
    }
}

/// The executor budget — both the per-stage materialization check and the recursive-CTE guard —
/// must honour a session `SET work_mem`, not only the process-wide `--work-mem` default it used to
/// read exclusively (the decisive probe: a recursion far above `SET work_mem` completed regardless
/// of the setting, and the OOM message cited the server default).
#[test]
fn set_work_mem_governs_the_statement_budget() {
    let engine = setup();
    let mut session = super::Session::new(&engine);
    // Seed two rows wide enough to blow a 1kB budget, inserted while the budget is still
    // unlimited. A stage of one row may hold up to the size limit of one value, so it takes two.
    let wide = "x".repeat(4096);
    for id in [1, 2] {
        session_run(
            &mut session,
            &engine,
            &format!("INSERT INTO users VALUES ({id}, '{wide}', 1, 1.0, TRUE)"),
        )
        .unwrap();
    }

    session_run(&mut session, &engine, "SET work_mem = '1kB'").unwrap();
    session_run(&mut session, &engine, "SELECT * FROM users WHERE id = 1")
        .expect("a stage of one row holds it past the work memory");
    // Per-stage budget: scanning the wide rows materializes far more than 1kB.
    let err = session_run(&mut session, &engine, "SELECT * FROM users")
        .expect_err("a 1kB session budget must trip on two 4kB rows");
    assert!(
        matches!(err, Error::Core(CoreError::OutOfMemory(_))),
        "expected OutOfMemory, got {err:?}"
    );
    // The message must cite the SESSION budget (1024 bytes), proving the SET was honoured —
    // The bug was precisely that the message cited the server default instead.
    let msg = err.to_string();
    assert!(msg.contains("1024"), "budget in message: {msg}");

    // The recursive-CTE guard reads the same session budget.
    let err = session_run(
        &mut session,
        &engine,
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 100000) \
         SELECT count(*) FROM r",
    )
    .expect_err("a 1kB session budget must stop the recursion");
    let msg = err.to_string();
    assert!(
        msg.contains("recursive CTE exceeded work_mem of 1024"),
        "recursion budget in message: {msg}"
    );

    // RESET returns to the process default (unlimited in this test binary): both statements
    // succeed again, including a recursion the 1kB budget would have stopped.
    session_run(&mut session, &engine, "RESET work_mem").unwrap();
    session_run(&mut session, &engine, "SELECT * FROM users").unwrap();
    session_run(
        &mut session,
        &engine,
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 2000) \
         SELECT count(*) FROM r",
    )
    .unwrap();
}

/// An unparseable `work_mem` is rejected loudly at SET time (SQLSTATE 22023,
/// `invalid_parameter_value`) instead of being stored and then silently ignored by the budget
/// check's fallback.
#[test]
fn set_work_mem_rejects_an_invalid_value() {
    let engine = setup();
    let mut session = super::Session::new(&engine);
    let err = session_run(&mut session, &engine, "SET work_mem = 'lots'")
        .expect_err("an unparseable work_mem must be rejected at SET time");
    assert!(
        matches!(
            &err,
            Error::Coded {
                sqlstate: "22023",
                ..
            }
        ),
        "expected 22023 invalid_parameter_value, got {err:?}"
    );
    // A valid value is accepted.
    session_run(&mut session, &engine, "SET work_mem = '64MB'").unwrap();

    // `statement_timeout` gets the same SET-time validation (it arms the wire server's
    // per-statement cancel timer; a typo must not silently disable it).
    let err = session_run(&mut session, &engine, "SET statement_timeout = 'banana'")
        .expect_err("an unparseable statement_timeout must be rejected at SET time");
    assert!(
        matches!(
            &err,
            Error::Coded {
                sqlstate: "22023",
                ..
            }
        ),
        "expected 22023 invalid_parameter_value, got {err:?}"
    );
    session_run(&mut session, &engine, "SET statement_timeout = '100ms'").unwrap();
}

// --- DDL -----------------------------------------------------------

#[test]
fn create_and_drop_table() {
    let engine = MockEngine::new();
    run("CREATE TABLE t (a INT)", &engine).unwrap();
    assert!(matches!(
        run("SELECT * FROM t", &engine).unwrap(),
        ExecutionResult::Rows { .. }
    ));
    run("DROP TABLE t", &engine).unwrap();
    // After drop, table is gone — analyzer rejects.
    assert!(matches!(
        run("SELECT * FROM t", &engine),
        Err(Error::TableNotFound { .. })
    ));
}

#[test]
fn create_if_not_exists_on_existing_is_noop() {
    let engine = setup();
    assert!(matches!(
        run("CREATE TABLE IF NOT EXISTS users (id INT)", &engine).unwrap(),
        ExecutionResult::Created(_)
    ));
}

#[test]
fn comment_on_table_and_column_execute() {
    let engine = setup();
    assert!(matches!(
        run("COMMENT ON TABLE users IS 'accounts'", &engine).unwrap(),
        ExecutionResult::Commented
    ));
    assert!(matches!(
        run("COMMENT ON COLUMN users.name IS NULL", &engine).unwrap(),
        ExecutionResult::Commented
    ));
    // The target must exist — the analyzer rejects a missing column before execution.
    assert!(matches!(
        run("COMMENT ON COLUMN users.ghost IS 'x'", &engine),
        Err(Error::ColumnNotFound { .. })
    ));
}

#[test]
fn explain_comment_renders_target() {
    let engine = setup();
    let (_, rows) = rows_of(run("EXPLAIN COMMENT ON COLUMN users.name IS 'x'", &engine).unwrap());
    let plan = format!("{rows:?}");
    assert!(plan.contains("Comment: COLUMN users.name"), "{plan}");
}

/// The rows of `information_schema.nusadb_comments`, as text, in the view's order.
fn comments(engine: &MockEngine) -> Vec<Vec<String>> {
    let (_, rows) = rows_of(
        run(
            "SELECT object_type, object_schema, table_name, object_name, description \
             FROM information_schema.nusadb_comments",
            engine,
        )
        .unwrap(),
    );
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .map(|v| match v {
                    Value::Text(s) => s,
                    Value::Null => "NULL".to_owned(),
                    other => format!("{other:?}"),
                })
                .collect()
        })
        .collect()
}

fn texts(row: &[&str]) -> Vec<String> {
    row.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn comments_are_stored_replaced_and_cleared() {
    let engine = setup();
    assert!(comments(&engine).is_empty());
    run("COMMENT ON TABLE users IS 'accounts'", &engine).unwrap();
    run("COMMENT ON COLUMN users.name IS 'display name'", &engine).unwrap();
    assert_eq!(
        comments(&engine),
        vec![
            texts(&["COLUMN", "public", "users", "name", "display name"]),
            texts(&["TABLE", "public", "users", "users", "accounts"]),
        ]
    );
    // A second comment replaces the first; `IS NULL` removes it.
    run("COMMENT ON TABLE users IS 'people'", &engine).unwrap();
    run("COMMENT ON COLUMN users.name IS NULL", &engine).unwrap();
    assert_eq!(
        comments(&engine),
        vec![texts(&["TABLE", "public", "users", "users", "people"])]
    );
    // Clearing a comment that was never set is not an error.
    run("COMMENT ON COLUMN users.age IS NULL", &engine).unwrap();
}

#[test]
fn comment_follows_table_and_column_renames_and_drops() {
    let engine = setup();
    run("COMMENT ON TABLE users IS 'accounts'", &engine).unwrap();
    run("COMMENT ON COLUMN users.name IS 'display name'", &engine).unwrap();
    run("ALTER TABLE users RENAME COLUMN name TO full_name", &engine).unwrap();
    run("ALTER TABLE users RENAME TO people", &engine).unwrap();
    assert_eq!(
        comments(&engine),
        vec![
            texts(&["COLUMN", "public", "people", "full_name", "display name"]),
            texts(&["TABLE", "public", "people", "people", "accounts"]),
        ]
    );
    run("ALTER TABLE people DROP COLUMN full_name", &engine).unwrap();
    assert_eq!(
        comments(&engine),
        vec![texts(&["TABLE", "public", "people", "people", "accounts"])]
    );
    run("DROP TABLE people", &engine).unwrap();
    assert!(comments(&engine).is_empty());
    // A new table under the old name starts without a comment.
    run("CREATE TABLE people (id INT)", &engine).unwrap();
    assert!(comments(&engine).is_empty());
}

#[test]
fn comment_on_missing_objects_reports_each_kind() {
    let engine = setup();
    let code = |sql: &str| run(sql, &engine).unwrap_err().sqlstate();
    assert_eq!(code("COMMENT ON CONSTRAINT nope ON users IS 'x'"), "42704");
    assert_eq!(code("COMMENT ON TRIGGER nope ON users IS 'x'"), "42704");
    assert_eq!(code("COMMENT ON INDEX nope IS 'x'"), "42704");
    assert_eq!(code("COMMENT ON FUNCTION nope IS 'x'"), "42883");
    assert_eq!(code("COMMENT ON PROCEDURE nope IS 'x'"), "42883");
    assert_eq!(code("COMMENT ON VIEW nope IS 'x'"), "42P01");
    assert_eq!(code("COMMENT ON MATERIALIZED VIEW nope IS 'x'"), "42P01");
    assert_eq!(code("COMMENT ON SCHEMA nope IS 'x'"), "3F000");
    assert_eq!(code("COMMENT ON SEQUENCE nope IS 'x'"), "42704");
    assert_eq!(code("COMMENT ON TYPE nope IS 'x'"), "42704");
    assert_eq!(code("COMMENT ON DOMAIN nope IS 'x'"), "42704");
    // A table is not a view.
    assert_eq!(code("COMMENT ON VIEW users IS 'x'"), "42809");
}

#[test]
fn drop_if_exists_missing_is_noop() {
    let engine = MockEngine::new();
    assert!(matches!(
        run("DROP TABLE IF EXISTS ghost", &engine).unwrap(),
        ExecutionResult::Dropped
    ));
}

// --- ALTER TABLE ---------------------------------------------------

fn altered(result: ExecutionResult) {
    match result {
        ExecutionResult::Altered => {},
        other => panic!("expected Altered, got {other:?}"),
    }
}

/// `users` with two rows; one has a NULL `age`.
fn seeded_users() -> MockEngine {
    let engine = setup();
    run(
        "INSERT INTO users VALUES (1, 'alice', 30, 9.5, TRUE)",
        &engine,
    )
    .unwrap();
    run(
        "INSERT INTO users VALUES (2, 'bob', NULL, 1.0, FALSE)",
        &engine,
    )
    .unwrap();
    engine
}

/// Streaming oracle: `stream_op` must yield exactly what `execute_op` does, in the same order:
/// linear operators stream, blocking ones fall back to materialize. The materializing path is the
/// oracle.
fn assert_stream_eq_execute(sql: &str, engine: &MockEngine) {
    use crate::planner::PhysicalPlan;

    let logical = analyze(parse(sql).unwrap(), engine).unwrap();
    let PhysicalPlan::Select(op, _) = plan(logical) else {
        panic!("expected a SELECT plan for: {sql}");
    };
    let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
    let materialized = super::ops::execute_op(&op, engine, txn).unwrap();
    let mut source = super::stream::stream_op(&op, engine, txn).unwrap();
    let mut streamed = Vec::new();
    while let Some(row) = super::stream::RowSource::try_next(&mut *source).unwrap() {
        streamed.push(row);
    }
    engine.commit(txn).unwrap();
    assert_eq!(streamed, materialized, "stream_op != execute_op for: {sql}");
}

#[test]
fn stream_op_matches_execute_op_for_linear_and_blocking_plans() {
    let engine = seeded_users();
    for sql in [
        "SELECT * FROM users",                             // SeqScan
        "SELECT id, name FROM users",                      // Project
        "SELECT id FROM users WHERE age > 10",             // Filter + Project
        "SELECT id FROM users WHERE age IS NULL",          // Filter (NULL handling)
        "SELECT id, age FROM users WHERE age > 0 LIMIT 1", // Limit
        "SELECT id FROM users LIMIT 1 OFFSET 1",           // Limit with offset
        "SELECT id FROM users ORDER BY id",                // Sort -> materialize fallback
        "SELECT age, COUNT(*) FROM users GROUP BY age",    // GroupAggregate -> fallback
        "SELECT DISTINCT active FROM users",               // Distinct -> fallback
        // HashJoin streams its output: every kind must yield exactly the
        // materializing join's rows in the same order — matches per probe row, LEFT/FULL pads,
        // then the RIGHT/FULL unmatched-build drain, with USING coalescing applied per row.
        "SELECT u.name, v.name FROM users u JOIN users v ON u.id = v.id",
        "SELECT u.name, v.name FROM users u LEFT JOIN users v ON u.id = v.age",
        "SELECT u.name, v.name FROM users u RIGHT JOIN users v ON u.id = v.age",
        "SELECT u.name, v.name FROM users u FULL JOIN users v ON u.id = v.age",
        "SELECT u.id, v.id FROM users u JOIN users v ON u.id = v.id AND u.age > 10",
        "SELECT id, u.name FROM users u JOIN users v USING (id)",
        "SELECT COUNT(*) FROM users u JOIN users v ON u.id = v.id",
    ] {
        assert_stream_eq_execute(sql, &engine);
    }
}

#[test]
fn float_to_int_cast_rounds_and_rejects_out_of_range() {
    // FLOAT→INT must round and ERROR on non-finite / out-of-range, not silently saturate
    // (NaN→0, overflow→i64::MAX) as a successful wrong value.
    let engine = MockEngine::new();
    let one = |sql: &str| rows_of(run(sql, &engine).unwrap()).1;
    // Exponent literals are FLOAT (a bare `2.6` is exact NUMERIC); round half-away-zero.
    assert_eq!(one("SELECT CAST(26e-1 AS INT)"), vec![vec![Value::Int(3)]]);
    assert_eq!(
        one("SELECT CAST(-26e-1 AS INT)"),
        vec![vec![Value::Int(-3)]]
    );
    assert_eq!(one("SELECT CAST(24e-1 AS INT)"), vec![vec![Value::Int(2)]]);
    // 1e30 is far past i64::MAX → an honest error, not a saturated i64::MAX.
    assert!(
        matches!(
            run("SELECT CAST(1e30 AS INT)", &engine),
            Err(Error::InvalidValue { .. })
        ),
        "an out-of-range float→int cast must error"
    );
}

#[test]
fn alter_add_column_backfills_null_and_rows_still_decode() {
    let engine = seeded_users();
    altered(run("ALTER TABLE users ADD COLUMN tag TEXT", &engine).unwrap());
    // Every pre-existing row decodes under the widened schema with a NULL tag.
    let (cols, rows) = rows_of(run("SELECT id, tag FROM users", &engine).unwrap());
    assert_eq!(cols, ["id", "tag"]);
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(1), Value::Null],
            vec![Value::Int(2), Value::Null],
        ],
    );
    // A new row can populate the added column.
    run(
        "INSERT INTO users VALUES (3, 'carol', 40, 2.0, TRUE, 'vip')",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT tag FROM users WHERE id = 3", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Text("vip".to_owned())]]);
}

#[test]
fn string_literal_date_filter_returns_correct_rows_end_to_end() {
    // Full pipeline (analyze → plan → execute) for the ORM date-filter pattern. After the
    // extended-query `Bind` substitutes a `$1` date parameter (sent by the driver as text), the
    // statement is `WHERE d >= '<date>'` — an implicit-cast comparison. Assert it not only
    // type-checks but returns exactly the right rows, and that a range/IN bound works too.
    let engine = MockEngine::new();
    run("CREATE TABLE events (id INT NOT NULL, d DATE)", &engine).unwrap();
    for (id, d) in [(1, "2026-01-01"), (2, "2026-06-15"), (3, "2026-12-31")] {
        run(&format!("INSERT INTO events VALUES ({id}, '{d}')"), &engine).unwrap();
    }
    let ids = |sql: &str| -> Vec<Value> {
        rows_of(run(sql, &engine).unwrap())
            .1
            .into_iter()
            .map(|r| r[0].clone())
            .collect()
    };
    assert_eq!(
        ids("SELECT id FROM events WHERE d >= '2026-06-15' ORDER BY id"),
        vec![Value::Int(2), Value::Int(3)],
    );
    assert_eq!(
        ids("SELECT id FROM events WHERE d = '2026-01-01'"),
        vec![Value::Int(1)],
    );
    assert_eq!(
        ids("SELECT id FROM events WHERE d BETWEEN '2026-01-01' AND '2026-06-30' ORDER BY id"),
        vec![Value::Int(1), Value::Int(2)],
    );
    assert_eq!(
        ids("SELECT id FROM events WHERE d IN ('2026-01-01', '2026-12-31') ORDER BY id"),
        vec![Value::Int(1), Value::Int(3)],
    );
    // An unparseable date string still loud-rejects at evaluation — never a silent wrong row.
    assert!(run("SELECT id FROM events WHERE d >= 'not-a-date'", &engine).is_err());
}

#[test]
fn simple_case_with_untyped_null_operand_evaluates() {
    // A simple CASE whose operand is a bare untyped NULL (`CASE NULL WHEN … END`) must type the
    // operand from the WHEN values rather than raising "cannot infer the type of NULL". `NULL = <any>`
    // is NULL (never matches), so such a CASE falls through to ELSE — matching the reference engine.
    let engine = MockEngine::new();
    let one = |sql: &str| rows_of(run(sql, &engine).unwrap()).1;
    // Operand and WHEN both untyped NULL: `NULL = NULL` is NULL, so no branch matches → ELSE 2.
    assert_eq!(
        one("SELECT CASE NULL WHEN NULL THEN 1 ELSE 2 END"),
        vec![vec![Value::Int(2)]]
    );
    // Operand NULL typed from a concrete WHEN (int, then text); NULL never equals it → ELSE.
    assert_eq!(
        one("SELECT CASE NULL WHEN 5 THEN 1 ELSE 2 END"),
        vec![vec![Value::Int(2)]]
    );
    assert_eq!(
        one("SELECT CASE NULL WHEN 'a' THEN 1 ELSE 2 END"),
        vec![vec![Value::Int(2)]]
    );
    // No ELSE → the fall-through result is NULL, typed from the THEN branch (INT).
    assert_eq!(
        one("SELECT CASE NULL WHEN NULL THEN 1 END"),
        vec![vec![Value::Null]]
    );
}

#[test]
fn any_with_text_array_literal_filters_end_to_end() {
    // A bound array parameter `WHERE id = ANY($1)` becomes `id = ANY('{...}')` once the driver's
    // `{...}` text form is substituted. The array operand must coerce to an array of the probe's type
    // and match — exactly like the explicit `$1::int[]` form — returning the right rows.
    let engine = MockEngine::new();
    run("CREATE TABLE t (id INT NOT NULL, name TEXT)", &engine).unwrap();
    for (id, name) in [(1, "a"), (2, "b"), (3, "c"), (4, "d")] {
        run(&format!("INSERT INTO t VALUES ({id}, '{name}')"), &engine).unwrap();
    }
    let ids = |sql: &str| -> Vec<Value> {
        let mut r = rows_of(run(sql, &engine).unwrap())
            .1
            .into_iter()
            .map(|row| row[0].clone())
            .collect::<Vec<_>>();
        r.sort_by_key(|v| format!("{v:?}"));
        r
    };
    // int[] probe: only ids in the array match.
    assert_eq!(
        ids("SELECT id FROM t WHERE id = ANY('{1,3}')"),
        vec![Value::Int(1), Value::Int(3)]
    );
    // text[] probe against the name column.
    assert_eq!(
        ids("SELECT id FROM t WHERE name = ANY('{b,d}')"),
        vec![Value::Int(2), Value::Int(4)]
    );
    // ALL quantifier over a text array literal still type-checks and evaluates.
    assert_eq!(
        ids("SELECT id FROM t WHERE id <> ALL('{2,4}')"),
        vec![Value::Int(1), Value::Int(3)]
    );
    // An unparseable array literal loud-rejects at evaluation — never a silent wrong row.
    assert!(run("SELECT id FROM t WHERE id = ANY('{not,ints}')", &engine).is_err());
}

#[test]
fn window_function_over_group_by_ranks_aggregated_rows() {
    // A window function runs over the post-aggregation rows: its ORDER BY / PARTITION BY may name a
    // grouping aggregate (`rank() OVER (ORDER BY sum(x))`) or a group key, exactly the OLAP
    // "rank-groups-by-aggregate" shape. Previously rejected as "window functions together with
    // GROUP BY".
    let engine = MockEngine::new();
    run("CREATE TABLE emp (dept TEXT, sal INT)", &engine).unwrap();
    for (d, s) in [("a", 100), ("a", 200), ("b", 50), ("b", 50), ("c", 300)] {
        run(&format!("INSERT INTO emp VALUES ('{d}', {s})"), &engine).unwrap();
    }
    // rank() OVER (ORDER BY sum(sal) DESC): sums a=300, b=100, c=300 → 300s tie at rank 1, 100 at 3.
    assert_eq!(
        rows_of(
            run(
                "SELECT dept, sum(sal), rank() OVER (ORDER BY sum(sal) DESC) \
                 FROM emp GROUP BY dept ORDER BY dept",
                &engine
            )
            .unwrap()
        )
        .1,
        vec![
            vec![Value::Text("a".to_owned()), Value::Int(300), Value::Int(1)],
            vec![Value::Text("b".to_owned()), Value::Int(100), Value::Int(3)],
            vec![Value::Text("c".to_owned()), Value::Int(300), Value::Int(1)],
        ]
    );
    // Window ORDER BY a group key.
    assert_eq!(
        rows_of(
            run(
                "SELECT dept, rank() OVER (ORDER BY dept) FROM emp GROUP BY dept ORDER BY dept",
                &engine
            )
            .unwrap()
        )
        .1,
        vec![
            vec![Value::Text("a".to_owned()), Value::Int(1)],
            vec![Value::Text("b".to_owned()), Value::Int(2)],
            vec![Value::Text("c".to_owned()), Value::Int(3)],
        ]
    );
    // A scalar aggregate (no GROUP BY) is one group: the window runs over that single row.
    assert_eq!(
        rows_of(
            run(
                "SELECT row_number() OVER (ORDER BY count(*)) FROM emp",
                &engine
            )
            .unwrap()
        )
        .1,
        vec![vec![Value::Int(1)]]
    );
    // PARTITION BY a grouping aggregate: {a,b} share count 2, {c} is count 1.
    assert_eq!(
        rows_of(
            run(
                "SELECT dept, row_number() OVER (PARTITION BY count(*) ORDER BY dept) \
                 FROM emp GROUP BY dept ORDER BY dept",
                &engine
            )
            .unwrap()
        )
        .1,
        vec![
            vec![Value::Text("a".to_owned()), Value::Int(1)],
            vec![Value::Text("b".to_owned()), Value::Int(2)],
            vec![Value::Text("c".to_owned()), Value::Int(1)],
        ]
    );
    // A projected bare column that is neither grouped nor aggregated is still rejected.
    assert!(
        run(
            "SELECT sal, rank() OVER (ORDER BY count(*)) FROM emp GROUP BY dept",
            &engine
        )
        .is_err()
    );
}

#[test]
fn jsonb_agg_collects_values_into_a_json_array() {
    // JSONB_AGG collects every input value into a JSON array in input order, a NULL becoming JSON
    // `null` (unlike the NULL-skipping numeric aggregates); an empty group yields NULL; and an
    // in-aggregate ORDER BY reorders the elements before serialization.
    let engine = MockEngine::new();
    run("CREATE TABLE t (g INT, v INT)", &engine).unwrap();
    for (g, v) in [(1, "10"), (1, "20"), (1, "NULL"), (2, "30")] {
        run(&format!("INSERT INTO t VALUES ({g}, {v})"), &engine).unwrap();
    }
    let one = |sql: &str| rows_of(run(sql, &engine).unwrap()).1;
    // Input order, NULL kept as JSON null.
    assert_eq!(
        one("SELECT jsonb_agg(v) FROM t WHERE g = 1"),
        vec![vec![Value::Json("[10,20,null]".to_owned())]]
    );
    // ORDER BY v DESC: NULLs sort first (the DESC default), then 20, 10.
    assert_eq!(
        one("SELECT jsonb_agg(v ORDER BY v DESC) FROM t WHERE g = 1"),
        vec![vec![Value::Json("[null,20,10]".to_owned())]]
    );
    // An empty group is NULL, not an empty array.
    assert_eq!(
        one("SELECT jsonb_agg(v) FROM t WHERE g = 99"),
        vec![vec![Value::Null]]
    );
    // Per group; `json_agg` gives a json value in the reference's layout.
    assert_eq!(
        one("SELECT json_agg(v) FROM t WHERE g = 2"),
        vec![vec![Value::JsonText("[30]".to_owned())]]
    );
}

#[test]
fn jsonb_functions_accept_bare_string_literals() {
    // A bare string literal for a JSON (or `text[]` path) argument is the unknown-literal form an
    // ad-hoc query and many drivers use: `jsonb_object_keys('{...}')`, `jsonb_set('{...}', '{a}',
    // '9')`. It must type-check like the explicit `'...'::json` / `'{a}'::text[]` cast, not raise
    // `TypeMismatch: expected Json, found Text`.
    let engine = MockEngine::new();
    let rows = |sql: &str| rows_of(run(sql, &engine).unwrap()).1;

    // jsonb_object_keys (set-returning) — one row per top-level key.
    assert_eq!(
        rows(r#"SELECT jsonb_object_keys('{"a":1,"b":2}')"#),
        vec![
            vec![Value::Text("a".to_owned())],
            vec![Value::Text("b".to_owned())],
        ]
    );
    // jsonb_set (scalar, text path + text new-value literals) — mutate the value at the path.
    assert_eq!(
        rows(r#"SELECT jsonb_set('{"a":1,"b":2}', '{a}', '9')"#),
        vec![vec![Value::Json(r#"{"a":9,"b":2}"#.to_owned())]]
    );
    // The optional 4th (create-missing) argument still binds.
    assert_eq!(
        rows(r#"SELECT jsonb_set('{"a":1}', '{c}', '3', true)"#),
        vec![vec![Value::Json(r#"{"a":1,"c":3}"#.to_owned())]]
    );
    // An unparseable JSON literal loud-rejects at evaluation — never a silent wrong row.
    assert!(run("SELECT jsonb_object_keys('not json')", &engine).is_err());
}

#[test]
fn percentile_within_group_array_of_fractions_returns_an_array() {
    // `PERCENTILE_CONT(ARRAY[f1, f2, ...]) WITHIN GROUP (ORDER BY x)` returns one percentile per
    // fraction, as an array — the multi-quantile form a dashboard asks for in a single scan. It
    // desugars to one scalar percentile aggregate per fraction, collected into an array.
    let engine = MockEngine::new();
    run("CREATE TABLE t (v INT)", &engine).unwrap();
    for v in 1..=5 {
        run(&format!("INSERT INTO t VALUES ({v})"), &engine).unwrap();
    }
    let one = |sql: &str| rows_of(run(sql, &engine).unwrap()).1;
    // Continuous interpolation over 1..5: q0=1, q0.25=2, q0.5=3, q1=5 — all FLOAT.
    assert_eq!(
        one("SELECT PERCENTILE_CONT(ARRAY[0, 0.25, 0.5, 1]) WITHIN GROUP (ORDER BY v) FROM t"),
        vec![vec![Value::Array(vec![
            Value::Float(1.0),
            Value::Float(2.0),
            Value::Float(3.0),
            Value::Float(5.0),
        ])]]
    );
    // Discrete percentile returns actual data points (INT elements): d0=1, d0.5=3, d1=5.
    assert_eq!(
        one("SELECT PERCENTILE_DISC(ARRAY[0, 0.5, 1]) WITHIN GROUP (ORDER BY v) FROM t"),
        vec![vec![Value::Array(vec![
            Value::Int(1),
            Value::Int(3),
            Value::Int(5),
        ])]]
    );
    // The scalar form is unaffected — still a bare FLOAT, not a one-element array.
    assert_eq!(
        one("SELECT PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY v) FROM t"),
        vec![vec![Value::Float(3.0)]]
    );
    // A fraction outside [0, 1] anywhere in the array still loud-rejects.
    assert!(
        run(
            "SELECT PERCENTILE_CONT(ARRAY[0.5, 2.0]) WITHIN GROUP (ORDER BY v) FROM t",
            &engine
        )
        .is_err()
    );
}

#[test]
fn cte_is_visible_inside_subqueries_and_set_operation_branches() {
    // A `WITH` CTE scopes over the whole statement, not just the top-level FROM: a subquery (scalar /
    // IN / EXISTS) and every branch of a UNION/INTERSECT/EXCEPT can reference it. Previously each of
    // these raised "table a not found" (subqueries) or was rejected outright (set operations).
    let engine = MockEngine::new();
    run("CREATE TABLE t (x INT)", &engine).unwrap();
    run("INSERT INTO t VALUES (1), (2), (3)", &engine).unwrap();
    let ids = |sql: &str| -> Vec<Value> {
        rows_of(run(sql, &engine).unwrap())
            .1
            .into_iter()
            .map(|r| r[0].clone())
            .collect()
    };
    // Scalar subquery references the CTE.
    assert_eq!(
        ids("WITH a AS (SELECT x FROM t WHERE x = 1) SELECT (SELECT x FROM a)"),
        vec![Value::Int(1)]
    );
    // IN (subquery) references the CTE.
    assert_eq!(
        ids(
            "WITH a AS (SELECT x FROM t WHERE x < 3) SELECT x FROM t WHERE x IN (SELECT x FROM a) ORDER BY x"
        ),
        vec![Value::Int(1), Value::Int(2)]
    );
    // EXISTS (correlated subquery) references the CTE.
    assert_eq!(
        ids(
            "WITH a AS (SELECT x FROM t WHERE x = 2) SELECT x FROM t WHERE EXISTS (SELECT 1 FROM a WHERE a.x = t.x)"
        ),
        vec![Value::Int(2)]
    );
    // The CTE scopes over a set-operation branch (here the right branch of a UNION ALL).
    assert_eq!(
        ids(
            "WITH a AS (SELECT x FROM t WHERE x < 3) SELECT x FROM t WHERE x = 3 UNION ALL SELECT x FROM a ORDER BY x"
        ),
        vec![Value::Int(1), Value::Int(2), Value::Int(3)]
    );
    // The CTE is visible to both branches; UNION (distinct) dedups the two identical branches.
    assert_eq!(
        ids("WITH a AS (SELECT x FROM t WHERE x = 2) SELECT x FROM a UNION SELECT x FROM a"),
        vec![Value::Int(2)]
    );
}

#[test]
fn alter_add_not_null_column_on_nonempty_table_is_rejected() {
    let engine = seeded_users();
    assert!(matches!(
        run("ALTER TABLE users ADD COLUMN flag BOOL NOT NULL", &engine),
        Err(Error::NotNullViolation { .. }),
    ));
}

#[test]
fn alter_add_not_null_column_on_empty_table_is_ok() {
    let engine = setup();
    altered(run("ALTER TABLE users ADD COLUMN flag BOOL NOT NULL", &engine).unwrap());
}

#[test]
fn alter_drop_column_rewrites_rows() {
    let engine = seeded_users();
    altered(run("ALTER TABLE users DROP COLUMN age", &engine).unwrap());
    // The dropped column is gone and the remaining values stay aligned.
    let (cols, rows) = rows_of(run("SELECT id, name, score FROM users", &engine).unwrap());
    assert_eq!(cols, ["id", "name", "score"]);
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Int(1),
                Value::Text("alice".to_owned()),
                Value::Float(9.5)
            ],
            vec![
                Value::Int(2),
                Value::Text("bob".to_owned()),
                Value::Float(1.0)
            ],
        ],
    );
    // `age` no longer resolves.
    assert!(matches!(
        run("SELECT age FROM users", &engine),
        Err(Error::ColumnNotFound { .. }),
    ));
}

#[test]
fn alter_column_type_casts_stored_values() {
    let engine = seeded_users();
    altered(
        run(
            "ALTER TABLE users ALTER COLUMN score SET DATA TYPE TEXT",
            &engine,
        )
        .unwrap(),
    );
    let (_, rows) = rows_of(run("SELECT score FROM users WHERE id = 1", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Text("9.5".to_owned())]]);
}

#[test]
fn alter_set_not_null_rejects_existing_nulls() {
    let engine = seeded_users();
    // Row 2 has a NULL age, so the validating scan must fail.
    assert!(matches!(
        run("ALTER TABLE users ALTER COLUMN age SET NOT NULL", &engine),
        Err(Error::NotNullViolation { .. }),
    ));
}

#[test]
fn alter_rename_column_is_catalog_only() {
    let engine = seeded_users();
    altered(run("ALTER TABLE users RENAME COLUMN name TO full_name", &engine).unwrap());
    let (cols, _) = rows_of(run("SELECT id, full_name FROM users", &engine).unwrap());
    assert_eq!(cols, ["id", "full_name"]);
    assert!(matches!(
        run("SELECT name FROM users", &engine),
        Err(Error::ColumnNotFound { .. }),
    ));
}

#[test]
fn alter_missing_table_if_exists_is_noop() {
    let engine = setup();
    altered(run("ALTER TABLE IF EXISTS ghost ADD COLUMN x INT", &engine).unwrap());
}

// --- ANALYZE -------------------------------------------------------

#[test]
fn analyze_persists_table_and_column_stats() {
    let engine = setup();
    for (id, age) in [(1, 30), (2, 30), (3, 25)] {
        run(
            &format!("INSERT INTO users VALUES ({id}, 'n', {age}, 1.0, TRUE)"),
            &engine,
        )
        .unwrap();
    }
    match run("ANALYZE TABLE users", &engine).unwrap() {
        ExecutionResult::Analyzed { table, columns } => {
            assert_eq!(table, "users");
            assert_eq!(columns, 5);
        },
        other => panic!("expected Analyzed, got {other:?}"),
    }
    let id = StorageEngine::lookup_table(&engine, "users")
        .unwrap()
        .unwrap()
        .id;
    let stats = StorageEngine::table_stats(&engine, id).unwrap().unwrap();
    assert_eq!(stats.row_count, 3);
    assert_eq!(stats.columns.len(), 5);
    // `age` column: 2 distinct values, no NULLs.
    let age = stats.columns.iter().find(|c| c.column == "age").unwrap();
    assert_eq!(age.distinct_count, 2);
    assert_eq!(age.null_count, 0);
}

#[test]
fn analyze_specific_columns_only() {
    let engine = setup();
    run("INSERT INTO users VALUES (1, 'a', 1, 1.0, TRUE)", &engine).unwrap();
    match run("ANALYZE TABLE users FOR COLUMNS id, age", &engine).unwrap() {
        ExecutionResult::Analyzed { columns, .. } => assert_eq!(columns, 2),
        other => panic!("expected Analyzed, got {other:?}"),
    }
    let id = StorageEngine::lookup_table(&engine, "users")
        .unwrap()
        .unwrap()
        .id;
    let stats = StorageEngine::table_stats(&engine, id).unwrap().unwrap();
    assert_eq!(stats.columns.len(), 2);
    assert!(
        stats
            .columns
            .iter()
            .all(|c| c.column == "id" || c.column == "age")
    );
}

#[test]
fn analyze_missing_table_is_rejected() {
    let engine = setup();
    assert!(matches!(
        run("ANALYZE TABLE ghost", &engine),
        Err(Error::TableNotFound { .. }),
    ));
}

/// The limit-aware top-N pass is **result-identical** to the full sort's
/// first rows — same rows, same order, including tie stability, DESC, and NULL placement. Proven
/// differentially: `ORDER BY … LIMIT k` (top-N path) equals `ORDER BY …` (full sort) truncated to
/// `k`, over data with duplicate keys and NULLs.
#[test]
fn top_n_sort_is_result_identical_to_full_sort() {
    let engine = MockEngine::new();
    run("CREATE TABLE t (id INT NOT NULL, grp INT)", &engine).unwrap();
    // 60 rows: `grp` has heavy duplicates (id % 7) plus some NULLs, so ties and null-ordering are
    // exercised; `id` is unique so the tie-break is observable through the projected `id`.
    for id in 0..60 {
        let grp = if id % 11 == 0 {
            "NULL".to_owned()
        } else {
            (id % 7).to_string()
        };
        run(&format!("INSERT INTO t VALUES ({id}, {grp})"), &engine).unwrap();
    }

    // For each ORDER BY shape, the top-N result must equal the full-sort result truncated to k.
    for order in [
        "grp",
        "grp DESC",
        "grp NULLS FIRST",
        "grp DESC NULLS LAST",
        "grp, id DESC",
    ] {
        let full =
            rows_of(run(&format!("SELECT id, grp FROM t ORDER BY {order}"), &engine).unwrap()).1;
        for k in [0_usize, 1, 5, 13, 60, 100] {
            let topn = rows_of(
                run(
                    &format!("SELECT id, grp FROM t ORDER BY {order} LIMIT {k}"),
                    &engine,
                )
                .unwrap(),
            )
            .1;
            let expected: Vec<Row> = full.iter().take(k).cloned().collect();
            assert_eq!(
                topn, expected,
                "top-{k} of `ORDER BY {order}` must equal the full sort's first {k} rows"
            );
        }
    }

    // The reported repro plans (and EXPLAINs) as a bounded top-N, not a full sort.
    let plan = explain_lines("EXPLAIN SELECT id FROM t ORDER BY id LIMIT 5", &engine).join("\n");
    assert!(
        plan.contains("Sort (1 key(s)) top-5"),
        "ORDER BY id LIMIT 5 must plan a top-5 sort, got:\n{plan}"
    );
}

/// The limit-aware ranking window (computing over only the first `m`
/// rows) is **result-identical** to the full materializing computation's first `m` rows — same
/// rows, same order, same ranking values — including ties in the window order. Proven
/// differentially: `... OVER (ORDER BY grp) ... ORDER BY grp LIMIT k` (top-N path) equals the same
/// query without the LIMIT (full path) truncated to `k`, for `ROW_NUMBER` / `RANK` / `DENSE_RANK`.
#[test]
fn top_n_ranking_window_is_result_identical_to_full() {
    let engine = MockEngine::new();
    run("CREATE TABLE t (id INT NOT NULL, grp INT)", &engine).unwrap();
    // Heavy ties in `grp` (id % 6) so the ranking's peer handling and the tie-break are exercised.
    for id in 0..50 {
        run(&format!("INSERT INTO t VALUES ({id}, {})", id % 6), &engine).unwrap();
    }
    for func in ["row_number()", "rank()", "dense_rank()"] {
        let full = rows_of(
            run(
                &format!("SELECT id, {func} OVER (ORDER BY grp) FROM t ORDER BY grp"),
                &engine,
            )
            .unwrap(),
        )
        .1;
        for k in [0_usize, 1, 5, 13, 50, 80] {
            let topn = rows_of(
                run(
                    &format!("SELECT id, {func} OVER (ORDER BY grp) FROM t ORDER BY grp LIMIT {k}"),
                    &engine,
                )
                .unwrap(),
            )
            .1;
            let expected: Vec<Row> = full.iter().take(k).cloned().collect();
            assert_eq!(
                topn, expected,
                "top-{k} ranking window `{func}` must equal the full computation's first {k} rows"
            );
        }
    }

    // The plan shows the bounded window (an EXPLAIN diagnostic).
    let plan = explain_lines(
        "EXPLAIN SELECT id, row_number() OVER (ORDER BY grp) FROM t ORDER BY grp LIMIT 3",
        &engine,
    )
    .join("\n");
    assert!(
        plan.contains("Window (1 function(s)) top-3"),
        "the ranking window must plan a top-3, got:\n{plan}"
    );
}

#[test]
fn analyze_is_deterministic() {
    let engine = setup();
    for i in 0..20 {
        run(
            &format!("INSERT INTO users VALUES ({i}, 'n', {}, 1.0, TRUE)", i % 4),
            &engine,
        )
        .unwrap();
    }
    let id = StorageEngine::lookup_table(&engine, "users")
        .unwrap()
        .unwrap()
        .id;
    run("ANALYZE TABLE users", &engine).unwrap();
    let first = StorageEngine::table_stats(&engine, id).unwrap().unwrap();
    run("ANALYZE TABLE users", &engine).unwrap();
    let second = StorageEngine::table_stats(&engine, id).unwrap().unwrap();
    assert_eq!(first, second);
}

// --- EXPLAIN cost annotation ----------------------------

fn explain_lines(sql: &str, engine: &MockEngine) -> Vec<String> {
    let (_, rows) = rows_of(run(sql, engine).unwrap());
    rows.into_iter()
        .map(|r| match r.into_iter().next() {
            Some(Value::Text(s)) => s,
            other => panic!("expected text plan line, got {other:?}"),
        })
        .collect()
}

#[test]
fn explain_without_analyze_has_no_estimates() {
    let engine = setup();
    run("INSERT INTO users VALUES (1, 'a', 1, 1.0, TRUE)", &engine).unwrap();
    let lines = explain_lines("EXPLAIN SELECT * FROM users WHERE id = 1", &engine);
    assert!(
        lines.iter().all(|l| !l.contains("est. rows")),
        "unexpected estimate before ANALYZE: {lines:?}",
    );
}

#[test]
fn explain_after_analyze_annotates_estimated_rows() {
    let engine = setup();
    for i in 0..8 {
        run(
            &format!("INSERT INTO users VALUES ({i}, 'n', {i}, 1.0, TRUE)"),
            &engine,
        )
        .unwrap();
    }
    run("ANALYZE TABLE users", &engine).unwrap();
    let lines = explain_lines("EXPLAIN SELECT * FROM users WHERE id = 3", &engine);
    // SeqScan sees all 8 rows; the equality filter on a unique column keeps ~1.
    let seqscan = lines.iter().find(|l| l.contains("SeqScan")).unwrap();
    assert!(seqscan.contains("est. rows=8"), "seqscan: {seqscan}");
    let filter = lines.iter().find(|l| l.contains("Filter")).unwrap();
    assert!(filter.contains("est. rows=1"), "filter: {filter}");
}

// --- Column encryption ----------------------------------

#[test]
fn encrypt_decrypt_round_trips_through_storage() {
    let engine = MockEngine::new();
    run("CREATE TABLE t (id INT NOT NULL, secret TEXT)", &engine).unwrap();
    run("INSERT INTO t VALUES (1, encrypt('ssn-123', 'k'))", &engine).unwrap();

    // At rest the value is opaque ciphertext, not the plaintext.
    let (_, stored) = rows_of(run("SELECT secret FROM t", &engine).unwrap());
    let Value::Text(ct) = stored.first().and_then(|r| r.first()).unwrap() else {
        panic!("expected text ciphertext");
    };
    assert_ne!(ct, "ssn-123");

    // decrypt(...) with the right key recovers it.
    let (_, plain) = rows_of(run("SELECT decrypt(secret, 'k') FROM t", &engine).unwrap());
    assert_eq!(plain, vec![vec![Value::Text("ssn-123".to_owned())]]);
}

#[test]
fn decrypt_with_wrong_key_errors() {
    let engine = MockEngine::new();
    run("CREATE TABLE t (id INT NOT NULL, secret TEXT)", &engine).unwrap();
    run(
        "INSERT INTO t VALUES (1, encrypt('secret', 'right'))",
        &engine,
    )
    .unwrap();
    assert!(matches!(
        run("SELECT decrypt(secret, 'wrong') FROM t", &engine),
        Err(Error::Decryption(_)),
    ));
}

#[test]
fn encrypt_is_deterministic_across_rows() {
    let engine = MockEngine::new();
    run("CREATE TABLE t (id INT NOT NULL, secret TEXT)", &engine).unwrap();
    run("INSERT INTO t VALUES (1, encrypt('x', 'k'))", &engine).unwrap();
    run("INSERT INTO t VALUES (2, encrypt('x', 'k'))", &engine).unwrap();
    let (_, rows) = rows_of(run("SELECT secret FROM t ORDER BY id", &engine).unwrap());
    assert_eq!(
        rows[0], rows[1],
        "same key+plaintext must encrypt identically"
    );
}

#[test]
fn encrypt_of_null_is_null() {
    let engine = MockEngine::new();
    run("CREATE TABLE t (id INT NOT NULL, secret TEXT)", &engine).unwrap();
    run("INSERT INTO t VALUES (1, NULL)", &engine).unwrap();
    let (_, rows) = rows_of(run("SELECT encrypt(secret, 'k') FROM t", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Null]]);
}

// --- INSERT --------------------------------------------------------

#[test]
fn insert_then_select_roundtrip() {
    let engine = setup();
    assert_eq!(
        inserted_count(
            run(
                "INSERT INTO users VALUES (1, 'alice', 30, 9.5, TRUE)",
                &engine,
            )
            .unwrap(),
        ),
        1,
    );
    let (cols, rows) = rows_of(run("SELECT * FROM users", &engine).unwrap());
    assert_eq!(cols, ["id", "name", "age", "score", "active"]);
    assert_eq!(
        rows,
        vec![vec![
            Value::Int(1),
            Value::Text("alice".to_owned()),
            Value::Int(30),
            Value::Float(9.5),
            Value::Bool(true),
        ]],
    );
}

#[test]
fn insert_multiple_rows() {
    let engine = setup();
    run(
        "INSERT INTO users (id, name) VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT id FROM users", &engine).unwrap());
    assert_eq!(rows.len(), 3);
}

#[test]
fn insert_null_into_nullable_column() {
    let engine = setup();
    run("INSERT INTO users (id, name) VALUES (1, NULL)", &engine).unwrap();
    let (_, rows) = rows_of(run("SELECT name FROM users", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Null]]);
}

#[test]
fn insert_missing_not_null_column_is_rejected() {
    let engine = setup();
    // `id` is NOT NULL but the column list omits it.
    let result = run("INSERT INTO users (name) VALUES ('alice')", &engine);
    assert!(matches!(result, Err(Error::NotNullViolation { .. })));
}

// --- SELECT --------------------------------------------------------

#[test]
fn select_where_filters_rows() {
    let engine = setup();
    run(
        "INSERT INTO users (id, age) VALUES (1, 10), (2, 30), (3, 50)",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT id FROM users WHERE age > 20", &engine).unwrap());
    let ids: Vec<&Value> = rows.iter().map(|r| &r[0]).collect();
    assert_eq!(ids, vec![&Value::Int(2), &Value::Int(3)]);
}

#[test]
fn select_order_by_sorts_rows() {
    let engine = setup();
    run(
        "INSERT INTO users (id, age) VALUES (1, 30), (2, 10), (3, 20)",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT id FROM users ORDER BY age", &engine).unwrap());
    let ids: Vec<&Value> = rows.iter().map(|r| &r[0]).collect();
    assert_eq!(ids, vec![&Value::Int(2), &Value::Int(3), &Value::Int(1)]);
}

#[test]
fn select_order_by_desc_sorts_descending() {
    let engine = setup();
    run("INSERT INTO users (id) VALUES (1), (2), (3)", &engine).unwrap();
    let (_, rows) = rows_of(run("SELECT id FROM users ORDER BY id DESC", &engine).unwrap());
    let ids: Vec<&Value> = rows.iter().map(|r| &r[0]).collect();
    assert_eq!(ids, vec![&Value::Int(3), &Value::Int(2), &Value::Int(1)]);
}

#[test]
fn select_limit_caps_row_count() {
    let engine = setup();
    run(
        "INSERT INTO users (id) VALUES (1), (2), (3), (4), (5)",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT id FROM users LIMIT 2", &engine).unwrap());
    assert_eq!(rows.len(), 2);
}

#[test]
fn select_computed_projection() {
    let engine = setup();
    run("INSERT INTO users (id, age) VALUES (1, 30)", &engine).unwrap();
    let (_, rows) = rows_of(run("SELECT age + 1 FROM users", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Int(31)]]);
}

#[test]
fn select_is_null_handling() {
    let engine = setup();
    run(
        "INSERT INTO users (id, name) VALUES (1, NULL), (2, 'x')",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT id FROM users WHERE name IS NULL", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
}

#[test]
fn select_without_from_returns_literal() {
    let engine = MockEngine::new();
    let (cols, rows) = rows_of(run("SELECT 1", &engine).unwrap());
    assert_eq!(cols.len(), 1);
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
}

#[test]
fn select_null_sorts_last_in_ascending() {
    let engine = setup();
    run(
        "INSERT INTO users (id, age) VALUES (1, NULL), (2, 10), (3, NULL), (4, 20)",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT id FROM users ORDER BY age", &engine).unwrap());
    // age order: 10, 20, NULL, NULL → ids 2, 4, then (1, 3) in either order.
    let ids: Vec<i64> = rows
        .iter()
        .map(|r| if let Value::Int(i) = &r[0] { *i } else { 0 })
        .collect();
    assert_eq!(&ids[..2], &[2, 4]);
    assert!(ids[2..].contains(&1) && ids[2..].contains(&3));
}

// --- UPDATE / DELETE ----------------------------------------------

#[test]
fn update_with_filter() {
    let engine = setup();
    run(
        "INSERT INTO users (id, age) VALUES (1, 10), (2, 20), (3, 30)",
        &engine,
    )
    .unwrap();
    let count = updated_count(run("UPDATE users SET age = 99 WHERE id = 2", &engine).unwrap());
    assert_eq!(count, 1);
    let (_, rows) = rows_of(run("SELECT age FROM users WHERE id = 2", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Int(99)]]);
}

#[test]
fn update_no_match_returns_zero() {
    let engine = setup();
    run("INSERT INTO users (id) VALUES (1)", &engine).unwrap();
    let count = updated_count(run("UPDATE users SET age = 1 WHERE id = 999", &engine).unwrap());
    assert_eq!(count, 0);
}

#[test]
fn update_can_reference_columns() {
    let engine = setup();
    run("INSERT INTO users (id, age) VALUES (1, 10)", &engine).unwrap();
    run("UPDATE users SET age = age + 5", &engine).unwrap();
    let (_, rows) = rows_of(run("SELECT age FROM users", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Int(15)]]);
}

#[test]
fn delete_with_filter() {
    let engine = setup();
    run("INSERT INTO users (id) VALUES (1), (2), (3)", &engine).unwrap();
    let count = deleted_count(run("DELETE FROM users WHERE id = 2", &engine).unwrap());
    assert_eq!(count, 1);
    let (_, rows) = rows_of(run("SELECT id FROM users", &engine).unwrap());
    assert_eq!(rows.len(), 2);
}

#[test]
fn delete_all_rows() {
    let engine = setup();
    run("INSERT INTO users (id) VALUES (1), (2)", &engine).unwrap();
    let count = deleted_count(run("DELETE FROM users", &engine).unwrap());
    assert_eq!(count, 2);
    let (_, rows) = rows_of(run("SELECT id FROM users", &engine).unwrap());
    assert!(rows.is_empty());
}

// --- Runtime errors ------------------------------------------------

// --- EXPLAIN -------------------------------------------------------

#[test]
fn explain_select_returns_plan_lines() {
    let engine = setup();
    let (cols, rows) = rows_of(
        run(
            "EXPLAIN SELECT * FROM users WHERE id = 1 ORDER BY id LIMIT 5",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(cols, ["plan"]);
    let text: Vec<String> = rows
        .iter()
        .map(|r| {
            if let Value::Text(s) = &r[0] {
                s.clone()
            } else {
                panic!("expected Text")
            }
        })
        .collect();
    let joined = text.join("\n");
    assert!(joined.contains("Limit 5"));
    assert!(joined.contains("Project"));
    assert!(joined.contains("Sort"));
    assert!(joined.contains("Filter"));
    assert!(joined.contains("SeqScan: users"));
}

#[test]
fn explain_format_json_emits_a_plan_tree() {
    let engine = setup();
    let (cols, rows) = rows_of(
        run(
            "EXPLAIN FORMAT JSON SELECT * FROM users WHERE id = 1 ORDER BY id LIMIT 5",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(cols, ["plan"]);
    // A single row holding the whole pretty-printed document.
    assert_eq!(rows.len(), 1);
    let Value::Text(doc) = &rows[0][0] else {
        panic!("expected a JSON text document");
    };
    let parsed: serde_json::Value = serde_json::from_str(doc).expect("valid JSON");
    // The root is the outermost operator; children nest the rest of the pipeline.
    let root = &parsed["plan"];
    assert_eq!(root["node"], "Limit 5");
    // Walk down and confirm the scan sits at the bottom of the `children` chain.
    let mut node = root;
    let mut labels = vec![node["node"].as_str().unwrap_or("").to_owned()];
    while let Some(child) = node["children"].as_array().and_then(|c| c.first()) {
        node = child;
        labels.push(node["node"].as_str().unwrap_or("").to_owned());
    }
    assert!(
        labels.iter().any(|l| l == "SeqScan: users"),
        "scan missing from tree: {labels:?}",
    );
    assert!(labels.iter().any(|l| l.starts_with("Sort")), "{labels:?}");
    assert!(labels.iter().any(|l| l == "Filter"), "{labels:?}");
}

/// A plan of ordinary depth is printed as fully indented JSON; past the indented depth each level
/// is written at the deepest indentation, so the document grows with the number of plan nodes.
#[test]
fn explain_format_json_grows_with_the_plan_not_with_its_depth_squared() {
    let engine = setup();
    let doc = |sql: &str| {
        let (_, rows) = rows_of(run(sql, &engine).unwrap());
        let Value::Text(doc) = &rows[0][0] else {
            panic!("expected a JSON text document");
        };
        doc.clone()
    };
    let shallow = doc("EXPLAIN FORMAT JSON SELECT * FROM users WHERE id = 1 ORDER BY id LIMIT 5");
    let parsed: serde_json::Value = serde_json::from_str(&shallow).expect("valid JSON");
    assert_eq!(
        shallow,
        serde_json::to_string_pretty(&parsed).unwrap(),
        "an ordinary plan is indented in full"
    );
    // A chain of derived tables nests one plan level (two JSON levels) per table.
    let nested = |n: usize| {
        let mut sql = "SELECT id FROM users".to_owned();
        for _ in 0..n {
            sql = format!("SELECT id FROM ({sql}) s WHERE id > 0");
        }
        format!("EXPLAIN FORMAT JSON {sql}")
    };
    let (half, full) = (doc(&nested(150)), doc(&nested(300)));
    let nodes = full.matches("\"node\": ").count();
    assert!(nodes >= 300, "{nodes} plan nodes");
    let widest = full
        .lines()
        .map(|line| line.len() - line.trim_start().len())
        .max();
    assert_eq!(widest, Some(128), "indentation stops at 64 levels");
    assert!(
        full.len() < half.len() * 21 / 10,
        "{} bytes at 150 levels, {} at 300",
        half.len(),
        full.len()
    );
}

/// A sort key that repeats an earlier key's column is sorted by once: the plan keeps one key per
/// column, in the order the columns first appear.
#[test]
fn explain_sorts_by_a_repeated_column_once() {
    let engine = setup();
    let lines = explain_lines(
        "EXPLAIN SELECT id, name FROM users ORDER BY id, id, id DESC, name, id",
        &engine,
    );
    assert!(
        lines.iter().any(|l| l.contains("Sort (2 key(s))")),
        "{lines:?}"
    );
}

#[test]
fn explain_format_json_verbose_includes_output_columns() {
    let engine = setup();
    let lines = explain_lines("EXPLAIN VERBOSE SELECT id, name FROM users", &engine);
    // Sanity: the text form carries an Output line; the JSON form lifts it to an `output` array.
    assert!(lines.iter().any(|l| l.starts_with("Output:")));

    let (_, rows) = rows_of(
        run(
            "EXPLAIN VERBOSE FORMAT JSON SELECT id, name FROM users",
            &engine,
        )
        .unwrap(),
    );
    let Value::Text(doc) = &rows[0][0] else {
        panic!("expected JSON text");
    };
    let parsed: serde_json::Value = serde_json::from_str(doc).expect("valid JSON");
    let output = parsed["output"].as_array().expect("output array");
    let names: Vec<&str> = output.iter().filter_map(|v| v.as_str()).collect();
    assert_eq!(names, ["id", "name"]);
}

#[test]
fn explain_format_graphviz_is_rejected() {
    let engine = setup();
    assert!(matches!(
        run("EXPLAIN FORMAT GRAPHVIZ SELECT * FROM users", &engine),
        Err(Error::InvalidParameterValue(_)),
    ));
}

#[test]
fn explain_propagates_analyzer_errors() {
    let engine = setup();
    assert!(matches!(
        run("EXPLAIN SELECT * FROM ghost", &engine),
        Err(Error::TableNotFound { .. }),
    ));
}

#[test]
fn explain_does_not_execute() {
    let engine = setup();
    // EXPLAIN INSERT should NOT actually insert.
    run("EXPLAIN INSERT INTO users (id) VALUES (99)", &engine).unwrap();
    let (_, rows) = rows_of(run("SELECT id FROM users", &engine).unwrap());
    assert!(rows.is_empty());
}

#[test]
fn division_by_zero_aborts_select() {
    let engine = setup();
    run("INSERT INTO users (id, age) VALUES (1, 5)", &engine).unwrap();
    let result = run("SELECT age / 0 FROM users", &engine);
    assert!(matches!(result, Err(Error::DivisionByZero)));
}

// --- Hash join -----------------------------------------------------

/// `cust(id INT NOT NULL, name TEXT)` joined with `ord(uid INT, amount INT)`
/// — `uid` nullable so the NULL-key case is exercisable. Base data has no
/// NULL keys: customers 1,2,3; orders for 1 (×2), 2, and 5 (no customer).
fn setup_join() -> MockEngine {
    let engine = MockEngine::new();
    run("CREATE TABLE cust (id INT NOT NULL, name TEXT)", &engine).unwrap();
    run("CREATE TABLE ord (uid INT, amount INT)", &engine).unwrap();
    run(
        "INSERT INTO cust (id, name) VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        &engine,
    )
    .unwrap();
    run(
        "INSERT INTO ord (uid, amount) VALUES (1, 100), (1, 50), (2, 200), (5, 999)",
        &engine,
    )
    .unwrap();
    engine
}

#[test]
fn hash_inner_join_matches_pairs_in_order() {
    let engine = setup_join();
    let (_, rows) = rows_of(
        run(
            "SELECT cust.name, ord.amount FROM cust JOIN ord ON cust.id = ord.uid",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Text("a".to_owned()), Value::Int(100)],
            vec![Value::Text("a".to_owned()), Value::Int(50)],
            vec![Value::Text("b".to_owned()), Value::Int(200)],
        ],
    );
}

#[test]
fn hash_left_join_keeps_unmatched_left_null_padded() {
    let engine = setup_join();
    let (_, rows) = rows_of(
        run(
            "SELECT cust.name, ord.amount FROM cust LEFT JOIN ord ON cust.id = ord.uid",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Text("a".to_owned()), Value::Int(100)],
            vec![Value::Text("a".to_owned()), Value::Int(50)],
            vec![Value::Text("b".to_owned()), Value::Int(200)],
            vec![Value::Text("c".to_owned()), Value::Null], // customer 3, no order
        ],
    );
}

#[test]
fn hash_full_join_keeps_both_unmatched_sides() {
    let engine = setup_join();
    let (_, rows) = rows_of(
        run(
            "SELECT cust.name, ord.amount FROM cust FULL JOIN ord ON cust.id = ord.uid",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Text("a".to_owned()), Value::Int(100)],
            vec![Value::Text("a".to_owned()), Value::Int(50)],
            vec![Value::Text("b".to_owned()), Value::Int(200)],
            vec![Value::Text("c".to_owned()), Value::Null], // customer 3, no order
            vec![Value::Null, Value::Int(999)],             // order uid 5, no customer
        ],
    );
}

#[test]
fn hash_join_residual_filters_pairs() {
    let engine = setup_join();
    // amount > 60 drops the (1, 50) order from the matches.
    let (_, rows) = rows_of(
        run(
            "SELECT cust.name, ord.amount FROM cust JOIN ord \
                 ON cust.id = ord.uid AND ord.amount > 60",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Text("a".to_owned()), Value::Int(100)],
            vec![Value::Text("b".to_owned()), Value::Int(200)],
        ],
    );
}

#[test]
fn hash_join_null_key_never_matches() {
    let engine = MockEngine::new();
    run("CREATE TABLE cust (id INT NOT NULL, name TEXT)", &engine).unwrap();
    run("CREATE TABLE ord (uid INT, amount INT)", &engine).unwrap();
    run("INSERT INTO cust (id, name) VALUES (1, 'a')", &engine).unwrap();
    // A NULL uid must not join to anything, even though both are "absent".
    run(
        "INSERT INTO ord (uid, amount) VALUES (1, 100), (NULL, 999)",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(
        run(
            "SELECT cust.name, ord.amount FROM cust JOIN ord ON cust.id = ord.uid",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(
        rows,
        vec![vec![Value::Text("a".to_owned()), Value::Int(100)]],
    );
}

// --- SELECT DISTINCT ----------------------------------------------

#[test]
fn distinct_removes_duplicates_first_seen_order() {
    let engine = setup();
    run(
        "INSERT INTO users (id, age) VALUES (1, 10), (2, 20), (3, 10), (4, 20)",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT DISTINCT age FROM users", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Int(10)], vec![Value::Int(20)]]);
}

#[test]
fn distinct_treats_null_as_not_distinct_from_null() {
    let engine = setup();
    run(
        "INSERT INTO users (id, name) VALUES (1, NULL), (2, NULL), (3, 'x')",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT DISTINCT name FROM users", &engine).unwrap());
    assert_eq!(
        rows,
        vec![vec![Value::Null], vec![Value::Text("x".to_owned())]],
    );
}

#[test]
fn distinct_over_multiple_columns() {
    let engine = setup();
    run(
        "INSERT INTO users (id, age) VALUES (1, 10), (1, 10), (1, 20)",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT DISTINCT id, age FROM users", &engine).unwrap());
    assert_eq!(rows.len(), 2);
}

#[test]
fn distinct_then_limit_caps_deduped_rows() {
    let engine = setup();
    run(
        "INSERT INTO users (id, age) VALUES (1, 10), (2, 10), (3, 20), (4, 30)",
        &engine,
    )
    .unwrap();
    let (_, rows) = rows_of(run("SELECT DISTINCT age FROM users LIMIT 2", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Int(10)], vec![Value::Int(20)]]);
}

// --- VACUUM --------------------------------------------------------

#[test]
fn vacuum_executes_as_recognized_statement() {
    let engine = MockEngine::new();
    // The SQL pathway is complete; the count is 0 until the storage engine
    // exposes reclamation through the treaty.
    assert!(matches!(
        run("VACUUM", &engine).unwrap(),
        ExecutionResult::Vacuumed(0),
    ));
}

#[test]
fn reindex_executes_as_a_noop() {
    // REINDEX of a database with no index from an earlier release has nothing to rebuild.
    let engine = MockEngine::new();
    assert!(matches!(
        run("REINDEX DATABASE nusadb", &engine).unwrap(),
        ExecutionResult::Reindexed,
    ));
    // Only the open database can be named.
    assert!(run("REINDEX DATABASE d", &engine).is_err());
    // A table that does not exist is an error.
    assert!(run("REINDEX TABLE t", &engine).is_err());
}

#[test]
fn explain_vacuum_formats_plan() {
    let engine = MockEngine::new();
    let (cols, rows) = rows_of(run("EXPLAIN VACUUM", &engine).unwrap());
    assert_eq!(cols, ["plan"]);
    let text: Vec<String> = rows
        .iter()
        .filter_map(|r| match r.first() {
            Some(Value::Text(s)) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert!(text.join("\n").contains("Vacuum"));
}

#[test]
fn explain_picks_hash_join_for_equi_and_nested_loop_otherwise() {
    let engine = setup_join();
    let plan_text = |sql: &str| -> String {
        let (_, rows) = rows_of(run(sql, &engine).unwrap());
        rows.iter()
            .filter_map(|r| match r.first() {
                Some(Value::Text(s)) => Some(s.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(
        plan_text("EXPLAIN SELECT cust.name FROM cust JOIN ord ON cust.id = ord.uid")
            .contains("HashJoin"),
    );
    assert!(
        plan_text("EXPLAIN SELECT cust.name FROM cust JOIN ord ON cust.id > ord.uid")
            .contains("NestedLoopJoin"),
    );
}

// --- WITH RECURSIVE ----------------------------------------

#[test]
fn recursive_cte_counts_up_with_union_all() {
    // The canonical counter: base = 1, recursive adds 1 while n < 5 → rows 1..=5.
    let engine = MockEngine::new();
    let (cols, rows) = rows_of(
        run(
            "WITH RECURSIVE nums AS \
                 (SELECT 1 AS n UNION ALL SELECT n + 1 FROM nums WHERE n < 5) \
                 SELECT n FROM nums ORDER BY n",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(cols, ["n"]);
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(1)],
            vec![Value::Int(2)],
            vec![Value::Int(3)],
            vec![Value::Int(4)],
            vec![Value::Int(5)],
        ],
    );
}

#[test]
fn recursive_cte_union_distinct_reaches_fixpoint() {
    // UNION (distinct) over a recursion that would otherwise loop: once n reaches its cap the
    // recursive term keeps producing the same row, which UNION drops — so the fixpoint terminates.
    let engine = MockEngine::new();
    let (_, rows) = rows_of(
        run(
            "WITH RECURSIVE nums AS \
                 (SELECT 1 AS n UNION SELECT CASE WHEN n < 3 THEN n + 1 ELSE n END FROM nums) \
                 SELECT n FROM nums ORDER BY n",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(1)],
            vec![Value::Int(2)],
            vec![Value::Int(3)]
        ],
    );
}

#[test]
fn recursive_cte_traverses_a_seeded_hierarchy() {
    // A classic transitive closure: walk an adjacency table from a root down every edge.
    let engine = MockEngine::new();
    run("CREATE TABLE edge (parent INT, child INT)", &engine).unwrap();
    for (p, c) in [(1, 2), (1, 3), (2, 4), (3, 5), (4, 6)] {
        run(&format!("INSERT INTO edge VALUES ({p}, {c})"), &engine).unwrap();
    }
    let (_, rows) = rows_of(
        run(
            "WITH RECURSIVE reach AS \
                 (SELECT child AS node FROM edge WHERE parent = 1 \
                  UNION ALL \
                  SELECT e.child FROM edge AS e JOIN reach ON e.parent = reach.node) \
             SELECT node FROM reach ORDER BY node",
            &engine,
        )
        .unwrap(),
    );
    // From root 1: 2, 3 (direct), then 4, 5 (their children), then 6 (under 4).
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(2)],
            vec![Value::Int(3)],
            vec![Value::Int(4)],
            vec![Value::Int(5)],
            vec![Value::Int(6)],
        ],
    );
}

#[test]
fn recursive_cte_explains_as_with_recursive() {
    let engine = MockEngine::new();
    let (_, rows) = rows_of(
        run(
            "EXPLAIN WITH RECURSIVE nums AS \
                 (SELECT 1 AS n UNION ALL SELECT n + 1 FROM nums WHERE n < 3) \
                 SELECT n FROM nums",
            &engine,
        )
        .unwrap(),
    );
    let text = rows
        .iter()
        .filter_map(|r| match r.first() {
            Some(Value::Text(s)) => Some(s.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("WithRecursive"), "plan was:\n{text}");
    assert!(
        text.contains("RecursiveCte (UNION ALL)"),
        "plan was:\n{text}"
    );
}

// --- Correlated subqueries --------------------------------

fn seeded_dept_emp() -> MockEngine {
    let engine = MockEngine::new();
    run("CREATE TABLE dept (id INT NOT NULL, name TEXT)", &engine).unwrap();
    run(
        "CREATE TABLE emp (id INT NOT NULL, dept INT, salary INT)",
        &engine,
    )
    .unwrap();
    for (id, name) in [(1, "eng"), (2, "sales"), (3, "empty")] {
        run(
            &format!("INSERT INTO dept VALUES ({id}, '{name}')"),
            &engine,
        )
        .unwrap();
    }
    for (id, dept, salary) in [(1, 1, 100), (2, 1, 200), (3, 2, 50)] {
        run(
            &format!("INSERT INTO emp VALUES ({id}, {dept}, {salary})"),
            &engine,
        )
        .unwrap();
    }
    engine
}

#[test]
fn correlated_exists_filters_on_outer_row() {
    let engine = seeded_dept_emp();
    // Departments that have at least one employee (the subquery references the outer `d.id`).
    let (_, rows) = rows_of(
        run(
            "SELECT name FROM dept d \
             WHERE EXISTS (SELECT 1 FROM emp e WHERE e.dept = d.id) \
             ORDER BY name",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Text("eng".to_owned())],
            vec![Value::Text("sales".to_owned())],
        ],
    );
}

#[test]
fn correlated_not_exists_keeps_unmatched_outer_rows() {
    let engine = seeded_dept_emp();
    let (_, rows) = rows_of(
        run(
            "SELECT name FROM dept d \
             WHERE NOT EXISTS (SELECT 1 FROM emp e WHERE e.dept = d.id)",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(rows, vec![vec![Value::Text("empty".to_owned())]]);
}

#[test]
fn correlated_scalar_subquery_in_where_compares_per_group_aggregate() {
    let engine = seeded_dept_emp();
    // Employees paid above their own department's average salary.
    let (_, rows) = rows_of(
        run(
            "SELECT id FROM emp e \
             WHERE salary > (SELECT AVG(salary) FROM emp WHERE dept = e.dept) \
             ORDER BY id",
            &engine,
        )
        .unwrap(),
    );
    // dept 1 avg = 150 → emp 2 (200) qualifies, emp 1 (100) does not; dept 2 avg = 50 → none above.
    assert_eq!(rows, vec![vec![Value::Int(2)]]);
}

#[test]
fn correlated_scalar_subquery_in_select_list_counts_per_outer_row() {
    let engine = seeded_dept_emp();
    let (cols, rows) = rows_of(
        run(
            "SELECT name, (SELECT COUNT(*) FROM emp e WHERE e.dept = d.id) AS n \
             FROM dept d ORDER BY name",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(cols, ["name", "n"]);
    assert_eq!(
        rows,
        vec![
            vec![Value::Text("empty".to_owned()), Value::Int(0)],
            vec![Value::Text("eng".to_owned()), Value::Int(2)],
            vec![Value::Text("sales".to_owned()), Value::Int(1)],
        ],
    );
}

#[test]
fn uncorrelated_subquery_still_resolves_once() {
    // A subquery with no outer reference keeps the resolve-once fast path (regression guard).
    let engine = seeded_dept_emp();
    let (_, rows) = rows_of(
        run(
            "SELECT id FROM emp WHERE salary > (SELECT AVG(salary) FROM emp) ORDER BY id",
            &engine,
        )
        .unwrap(),
    );
    // Overall avg = (100+200+50)/3 ≈ 116.67 → only emp 2 (200) is above.
    assert_eq!(rows, vec![vec![Value::Int(2)]]);
}

// --- Array operations: cardinality + `||` concat -----------

fn seeded_arrays() -> MockEngine {
    let engine = MockEngine::new();
    run("CREATE TABLE t (id INT NOT NULL, tags INT[])", &engine).unwrap();
    run("INSERT INTO t VALUES (1, '{10,20,30}')", &engine).unwrap();
    run("INSERT INTO t VALUES (2, '{}')", &engine).unwrap();
    run("INSERT INTO t VALUES (3, NULL)", &engine).unwrap();
    engine
}

#[test]
fn cardinality_counts_array_elements() {
    let engine = seeded_arrays();
    let (cols, rows) =
        rows_of(run("SELECT id, cardinality(tags) FROM t ORDER BY id", &engine).unwrap());
    assert_eq!(cols, ["id", "cardinality"]);
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(1), Value::Int(3)],
            vec![Value::Int(2), Value::Int(0)],
            // A NULL array yields a NULL count.
            vec![Value::Int(3), Value::Null],
        ],
    );
}

#[test]
fn cardinality_rejects_a_non_array_argument() {
    let engine = seeded_arrays();
    assert!(matches!(
        run("SELECT cardinality(id) FROM t", &engine),
        Err(Error::FunctionArgs(_)),
    ));
}

#[test]
fn array_concat_merges_arrays_and_elements() {
    let engine = seeded_arrays();
    let int = |n| Value::Int(n);
    let arr = |xs: &[i64]| Value::Array(xs.iter().copied().map(Value::Int).collect());

    // Array || array.
    let (_, rows) = rows_of(run("SELECT tags || tags FROM t WHERE id = 1", &engine).unwrap());
    assert_eq!(rows, vec![vec![arr(&[10, 20, 30, 10, 20, 30])]]);

    // Array || element (append) and element || array (prepend).
    let (_, rows) = rows_of(run("SELECT tags || 40 FROM t WHERE id = 1", &engine).unwrap());
    assert_eq!(rows, vec![vec![arr(&[10, 20, 30, 40])]]);
    let (_, rows) = rows_of(run("SELECT 5 || tags FROM t WHERE id = 1", &engine).unwrap());
    assert_eq!(rows, vec![vec![arr(&[5, 10, 20, 30])]]);

    // Concatenating onto the empty array, and NULL-strictness.
    let (_, rows) = rows_of(
        run(
            "SELECT cardinality(tags || tags) FROM t WHERE id = 2",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(rows, vec![vec![int(0)]]);
    let (_, rows) = rows_of(run("SELECT tags || tags FROM t WHERE id = 3", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Null]]);
}

#[test]
fn array_concat_rejects_a_mismatched_element_type() {
    let engine = seeded_arrays();
    assert!(matches!(
        run("SELECT tags || 'x' FROM t WHERE id = 1", &engine),
        Err(Error::TypeMismatch { .. }),
    ));
}

fn seeded_groups() -> MockEngine {
    let engine = MockEngine::new();
    run("CREATE TABLE g (grp INT NOT NULL, v INT)", &engine).unwrap();
    for (grp, v) in [(1, "10"), (1, "20"), (1, "NULL"), (2, "30")] {
        run(&format!("INSERT INTO g VALUES ({grp}, {v})"), &engine).unwrap();
    }
    engine
}

#[test]
fn array_agg_collects_values_per_group_including_nulls() {
    let engine = seeded_groups();
    let (cols, rows) = rows_of(
        run(
            "SELECT grp, array_agg(v) FROM g GROUP BY grp ORDER BY grp",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(cols, ["grp", "array_agg"]);
    // Group 1 keeps input order and the NULL; group 2 has a single value.
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Int(1),
                Value::Array(vec![Value::Int(10), Value::Int(20), Value::Null]),
            ],
            vec![Value::Int(2), Value::Array(vec![Value::Int(30)])],
        ],
    );
}

#[test]
fn array_agg_empty_group_is_null_and_distinct_dedups() {
    let engine = seeded_groups();
    // A scalar ARRAY_AGG over zero rows yields NULL, not an empty array.
    let (_, rows) = rows_of(run("SELECT array_agg(v) FROM g WHERE grp = 99", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Null]]);
    // DISTINCT drops duplicate values; a single NULL is kept.
    let (_, rows) =
        rows_of(run("SELECT array_agg(DISTINCT v) FROM g WHERE grp = 1", &engine).unwrap());
    assert_eq!(
        rows,
        vec![vec![Value::Array(vec![
            Value::Int(10),
            Value::Int(20),
            Value::Null
        ])]],
    );
}

#[test]
fn array_agg_coerces_numeric_to_float_and_rejects_non_arrayable() {
    let engine = MockEngine::new();
    run("CREATE TABLE n (x NUMERIC, j JSON)", &engine).unwrap();
    // NUMERIC is not a supported array element type, so ARRAY_AGG(NUMERIC) coerces to FLOAT[] —
    // the same NUMERIC→FLOAT coercion assignment allows — rather than silently a NUMERIC[] or, as
    // beforeerroring on a plain decimal literal. (Exact NUMERIC[] is a separate feature.)
    assert!(run("SELECT array_agg(x) FROM n", &engine).is_ok());
    // A genuinely non-arrayable element type (JSON) is still rejected.
    assert!(matches!(
        run("SELECT array_agg(j) FROM n", &engine),
        Err(Error::Unsupported(_)),
    ));
}

// --- UNNEST set-returning function -------------------------

#[test]
fn unnest_expands_an_array_into_rows() {
    let engine = seeded_arrays();
    // One output row per element, with the scalar column repeated; empty/NULL arrays emit no rows.
    let (cols, rows) = rows_of(run("SELECT id, unnest(tags) FROM t", &engine).unwrap());
    assert_eq!(cols, ["id", "unnest"]);
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(1), Value::Int(10)],
            vec![Value::Int(1), Value::Int(20)],
            vec![Value::Int(1), Value::Int(30)],
        ],
    );
}

#[test]
fn unnest_alone_and_composed_with_concat() {
    let engine = seeded_arrays();
    // Bare UNNEST yields a single "unnest" column.
    let (cols, rows) = rows_of(run("SELECT unnest(tags) FROM t WHERE id = 1", &engine).unwrap());
    assert_eq!(cols, ["unnest"]);
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(10)],
            vec![Value::Int(20)],
            vec![Value::Int(30)]
        ],
    );
    // UNNEST over a concatenated array expands all six elements.
    let (_, rows) =
        rows_of(run("SELECT unnest(tags || tags) FROM t WHERE id = 1", &engine).unwrap());
    assert_eq!(rows.len(), 6);
}

#[test]
fn unnest_is_rejected_outside_the_select_list() {
    let engine = seeded_arrays();
    // In a WHERE predicate (not the SELECT list).
    assert!(matches!(
        run("SELECT id FROM t WHERE unnest(tags) > 5", &engine),
        Err(Error::Unsupported(_)),
    ));
    // Nested inside another expression in the SELECT list.
    assert!(matches!(
        run("SELECT unnest(tags) + 1 FROM t", &engine),
        Err(Error::Unsupported(_)),
    ));
    // Combined with aggregation.
    assert!(matches!(
        run("SELECT count(*), unnest(tags) FROM t", &engine),
        Err(Error::Unsupported(_)),
    ));
}

#[test]
fn unnest_rejects_a_non_array_argument() {
    let engine = seeded_arrays();
    assert!(matches!(
        run("SELECT unnest(id) FROM t", &engine),
        Err(Error::FunctionArgs(_)),
    ));
}

// --- JSON set-returning functions (c) -----------------------

fn seeded_json() -> MockEngine {
    let engine = MockEngine::new();
    run("CREATE TABLE j (id INT NOT NULL, doc JSON)", &engine).unwrap();
    run("INSERT INTO j VALUES (1, '[10,20,30]')", &engine).unwrap();
    run(
        r#"INSERT INTO j VALUES (2, '{"items":[{"n":1},{"n":2}],"k":"v"}')"#,
        &engine,
    )
    .unwrap();
    engine
}

#[test]
fn json_array_elements_expands_a_json_array() {
    let engine = seeded_json();
    let (cols, rows) = rows_of(
        run(
            "SELECT json_array_elements(doc) FROM j WHERE id = 1",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(cols, ["json_array_elements"]);
    assert_eq!(
        rows,
        vec![
            vec![Value::JsonText("10".to_owned())],
            vec![Value::JsonText("20".to_owned())],
            vec![Value::JsonText("30".to_owned())],
        ],
    );
    // A non-array document is refused, as the reference refuses it.
    let err = run(
        "SELECT json_array_elements(doc) FROM j WHERE id = 2",
        &engine,
    )
    .unwrap_err();
    assert_eq!(err.sqlstate(), "22023", "got {err}");
    assert!(err.to_string().contains("on a non-array"), "got {err}");
}

#[test]
fn jsonb_path_query_yields_matches() {
    let engine = seeded_json();
    // Wildcard fan-out then member access.
    let (cols, rows) = rows_of(
        run(
            "SELECT jsonb_path_query(doc, '$.items[*].n') FROM j WHERE id = 2",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(cols, ["jsonb_path_query"]);
    assert_eq!(
        rows,
        vec![
            vec![Value::Json("1".to_owned())],
            vec![Value::Json("2".to_owned())]
        ],
    );
    // A path that matches nothing yields no rows.
    let (_, rows) = rows_of(
        run(
            "SELECT jsonb_path_query(doc, '$.nope') FROM j WHERE id = 2",
            &engine,
        )
        .unwrap(),
    );
    assert!(rows.is_empty());
}

#[test]
fn jsonb_path_query_rejects_an_unsupported_path_at_runtime() {
    let engine = seeded_json();
    assert!(matches!(
        run(
            "SELECT jsonb_path_query(doc, 'items') FROM j WHERE id = 2",
            &engine,
        ),
        Err(Error::InvalidParameterValue(_)),
    ));
}

#[test]
fn json_srf_rejects_wrong_argument_type_and_arity() {
    let engine = seeded_json();
    // json_array_elements over a non-JSON argument. Accepting either of two variants let the
    // outcome drift; pin the class a client actually reads instead.
    let err = run("SELECT json_array_elements(id) FROM j", &engine)
        .expect_err("a non-JSON argument is refused");
    assert_eq!(err.sqlstate(), "42804", "got {err}");
    // jsonb_path_query needs two arguments.
    assert!(matches!(
        run("SELECT jsonb_path_query(doc) FROM j", &engine),
        Err(Error::FunctionArgs(_)),
    ));
}

// --- Vectorized execution path (wiring): opt-in, equivalent to the row path ---

#[test]
fn vectorized_path_matches_row_path() {
    let engine = seeded_users();
    run(
        "INSERT INTO users VALUES (3, 'carol', 40, 2.5, TRUE)",
        &engine,
    )
    .unwrap();
    run(
        "INSERT INTO users VALUES (4, 'dave', 22, 7.0, FALSE)",
        &engine,
    )
    .unwrap();

    // Plans built only from SeqScan / Filter / Project / Sort / Limit — the vectorized-supported
    // shapes. Each must return identical columns+rows on the row path and the batch path.
    let queries = [
        "SELECT id, name FROM users ORDER BY id",
        "SELECT id FROM users WHERE age > 25 ORDER BY id",
        "SELECT name, age FROM users WHERE active = TRUE ORDER BY name",
        "SELECT id FROM users WHERE age IS NULL",
        "SELECT id FROM users ORDER BY id DESC LIMIT 2 OFFSET 1",
        "SELECT id, age + 1 FROM users WHERE id <= 3 ORDER BY id",
        // Scalar aggregates (no GROUP BY) — the vectorized ScalarAggregate's SIMD COUNT/SUM/MIN/MAX
        // must match the row path exactly.
        "SELECT COUNT(*), COUNT(age), SUM(age), MIN(age), MAX(age) FROM users",
        "SELECT SUM(age) FROM users WHERE active = TRUE",
        "SELECT MIN(score), MAX(score), SUM(score) FROM users",
        // Grouped aggregates: the vectorized GroupedAggregate must match the
        // row path's output multiset AND its first-seen emission order (hence no ORDER BY on the
        // first two), including float SUM rounding, DISTINCT, and NULL-valued inputs.
        "SELECT active, COUNT(*) FROM users GROUP BY active",
        "SELECT age, COUNT(*), SUM(score), MIN(name), MAX(score) FROM users GROUP BY age",
        "SELECT active, COUNT(DISTINCT age), SUM(age) FROM users GROUP BY active ORDER BY active",
        "SELECT age, COUNT(*) FROM users WHERE score > 1.0 GROUP BY age ORDER BY age",
        "SELECT active, AVG(age) FROM users GROUP BY active ORDER BY active",
    ];
    for sql in queries {
        let row_path = rows_of(run(sql, &engine).unwrap());
        let batch_path = {
            let _g = crate::vectorized::scope(true);
            rows_of(run(sql, &engine).unwrap())
        };
        assert_eq!(row_path, batch_path, "vectorized mismatch for `{sql}`");
    }
}

#[test]
fn vectorized_path_matches_row_path_for_bytea() {
    // A present BYTEA value must materialize + read back identically on the row path and the
    // columnar (vectorized) Binary-array path. Regression guard for the batch BYTEA arm.
    let engine = MockEngine::new();
    run("CREATE TABLE blobs (id INT NOT NULL, b BYTEA)", &engine).unwrap();
    run(
        r"INSERT INTO blobs VALUES (1, '\x0102ff'), (2, NULL), (3, '\xdead')",
        &engine,
    )
    .unwrap();
    let sql = "SELECT id, b FROM blobs ORDER BY id";
    let row_path = rows_of(run(sql, &engine).unwrap());
    let batch_path = {
        let _g = crate::vectorized::scope(true);
        rows_of(run(sql, &engine).unwrap())
    };
    assert_eq!(row_path, batch_path, "vectorized BYTEA mismatch");
}

#[test]
fn vectorized_path_falls_back_for_unsupported_shapes() {
    // With the flag ON, plans with no vectorized operator (grouping sets, a FILTERed grouped call,
    // a scalar subquery predicate) still run correctly via the row-path fallback (try_build
    // returns None).
    let engine = seeded_users();
    let _g = crate::vectorized::scope(true);
    // ROLLUP plans as GroupingSetsAggregate, which has no vectorized operator.
    let (_, rows) = rows_of(
        run(
            "SELECT active, COUNT(*) FROM users GROUP BY ROLLUP(active)",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(rows.len(), 3); // two `active` groups + the super-aggregate row
    // A grouped call with FILTER needs row evaluation → GroupedAggregate refuses, row path runs.
    let (_, rows) = rows_of(
        run(
            "SELECT active, COUNT(*) FILTER (WHERE age > 25) FROM users GROUP BY active",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(rows.len(), 2);
    // A scalar-subquery predicate is not vectorizable → the whole plan falls back.
    let (_, rows) = rows_of(
        run(
            "SELECT id FROM users WHERE id = (SELECT MAX(id) FROM users)",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(rows, vec![vec![Value::Int(2)]]);
}

#[test]
fn vectorized_routing_uses_plan_time_scan_estimate() {
    // Selective routing: the planner annotates a single-table SELECT with
    // the scanned-row estimate from ANALYZE stats, and the executor routes to the batch path only
    // at/above the threshold — with no run-time stats fetch.
    let engine = seeded_users();
    let est_of = |engine: &MockEngine| -> Option<u64> {
        let logical = analyze(
            parse("SELECT id FROM users WHERE age > 25").unwrap(),
            engine,
        )
        .unwrap();
        match plan(logical) {
            crate::planner::PhysicalPlan::Select(_, est) => est,
            other => panic!("expected a SELECT plan, got {other:?}"),
        }
    };

    // Un-analyzed → no estimate → row path.
    assert_eq!(est_of(&engine), None);
    assert!(!super::meets_vectorize_threshold(0));

    let users = Catalog::lookup_table(&engine, "users")
        .unwrap()
        .expect("users table");
    let analyze_with = |rows: u64| {
        let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        engine
            .analyze_table(
                txn,
                users.id,
                &nusadb_core::TableStats {
                    row_count: rows,
                    page_count: 0,
                    columns: vec![],
                },
            )
            .unwrap();
        engine.commit(txn).unwrap();
    };

    // Analyzed at/above the threshold → estimate present and routes to the batch path.
    analyze_with(60_000);
    let est = est_of(&engine).expect("estimate present after ANALYZE");
    assert_eq!(est, 60_000);
    assert!(super::meets_vectorize_threshold(est));

    // A small analyzed count stays on the row path.
    analyze_with(100);
    let est = est_of(&engine).expect("estimate present");
    assert_eq!(est, 100);
    assert!(!super::meets_vectorize_threshold(est));
}

// --- per-column output types -----------------------------

#[test]
fn describe_column_types_align_with_names_and_resolve_types() {
    let engine = MockEngine::new();
    run(
        "CREATE TABLE typed (id INT NOT NULL, name TEXT, active BOOL, ts TIMESTAMP)",
        &engine,
    )
    .unwrap();
    let logical = analyze(
        parse("SELECT id, name, active, ts FROM typed").unwrap(),
        &engine,
    )
    .unwrap();
    let physical = plan(logical);

    let names = describe_columns(&physical);
    let types = describe_column_types(&physical);
    // Names and types describe the same columns, in the same order.
    assert_eq!(names, vec!["id", "name", "active", "ts"]);
    assert_eq!(
        types,
        vec![
            ColumnType::Int,
            ColumnType::Text,
            ColumnType::Bool,
            ColumnType::Timestamp,
        ]
    );
    assert_eq!(names.len(), types.len());
}

#[test]
fn describe_column_types_cover_returning_and_set_ops() {
    let engine = MockEngine::new();
    run("CREATE TABLE r (id INT NOT NULL, name TEXT)", &engine).unwrap();

    // INSERT ... RETURNING reports the projected column types.
    let returning = plan(
        analyze(
            parse("INSERT INTO r (id, name) VALUES (1, 'a') RETURNING id, name").unwrap(),
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(
        describe_columns(&returning).len(),
        describe_column_types(&returning).len()
    );
    assert_eq!(
        describe_column_types(&returning),
        vec![ColumnType::Int, ColumnType::Text]
    );

    // A set operation's types come from its leftmost branch and line up with its names.
    let set_op = plan(
        analyze(
            parse("SELECT id FROM r UNION SELECT id FROM r").unwrap(),
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(
        describe_columns(&set_op).len(),
        describe_column_types(&set_op).len()
    );
    assert_eq!(describe_column_types(&set_op), vec![ColumnType::Int]);
}

/// Evidence probe (run manually): how much of the hash-join cost is the generic
/// key path (`key_atoms`: expression eval + per-row `Vec<KeyAtom>` alloc + enum hashing)
/// versus an ideal single-int-key path (direct column access into a `HashMap<i64, _>`)?
/// Prints ns/row for build and probe on both paths over the same 1M-row data.
///
/// `cargo test -p nusadb-sql --release --lib apj2_int_key_path_evidence -- --ignored --nocapture`
#[test]
#[ignore = "manual evidence probe: 1M rows, run in release"]
fn apj2_int_key_path_evidence() {
    use std::time::Instant;

    use super::join::{KeySide, build_right_index, key_atoms};
    use crate::planner::{HashKey, TypedExpr, TypedExprKind};

    const N: usize = 1_000_000;
    const LEFT_WIDTH: usize = 2;

    // Two int columns per side; the join key (col 1) has ~10 duplicates per value.
    #[allow(clippy::cast_possible_wrap)]
    let rows: Vec<Row> = (0..N)
        .map(|i| vec![Value::Int(i as i64), Value::Int((i % 100_000) as i64)])
        .collect();
    let keys = vec![HashKey {
        left: TypedExpr {
            kind: TypedExprKind::Column(1),
            ty: ColumnType::Int,
        },
        right: TypedExpr {
            kind: TypedExprKind::Column(LEFT_WIDTH + 1),
            ty: ColumnType::Int,
        },
    }];
    let per_row = |d: std::time::Duration| d.as_nanos() / (N as u128);

    // Generic path, exactly as run_hash_join executes it today.
    let t = Instant::now();
    let generic_table = build_right_index(&rows, &keys, LEFT_WIDTH).unwrap();
    let generic_build = t.elapsed();
    let t = Instant::now();
    let mut generic_matches = 0usize;
    for row in &rows {
        if let Some(key) = key_atoms(&keys, row, KeySide::Left).unwrap()
            && let Some(indices) = generic_table.get(&key)
        {
            generic_matches += indices.len();
        }
    }
    let generic_probe = t.elapsed();

    // Ideal single-int-key path: direct column access, i64-keyed map, no eval / alloc / enum.
    let t = Instant::now();
    let mut int_table: HashMap<i64, Vec<usize>> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        if let Some(Value::Int(k)) = row.get(1) {
            int_table.entry(*k).or_default().push(index);
        }
    }
    let int_build = t.elapsed();
    let t = Instant::now();
    let mut int_matches = 0usize;
    for row in &rows {
        if let Some(Value::Int(k)) = row.get(1)
            && let Some(indices) = int_table.get(k)
        {
            int_matches += indices.len();
        }
    }
    let int_probe = t.elapsed();

    assert_eq!(generic_matches, int_matches);
    println!(
        "join key encoding over {N} rows ({generic_matches} matches):\n\
         generic build {} ns/row · generic probe {} ns/row\n\
         int     build {} ns/row · int     probe {} ns/row",
        per_row(generic_build),
        per_row(generic_probe),
        per_row(int_build),
        per_row(int_probe),
    );
}

/// Pins: the single-int-key fast path must (a) fire exactly on its gate — one key, both
/// sides bare Int-physical columns — and (b) produce probe results identical to the generic
/// [`key_atoms`] index over the same rows, including NULL keys (match nothing) and duplicates.
#[test]
fn apj2_join_index_int_path_gate_and_equivalence() {
    use super::join::{JoinIndex, build_left_index, build_right_index};
    use crate::planner::{HashKey, TypedExpr, TypedExprKind};

    let col = |ordinal: usize, ty: ColumnType| TypedExpr {
        kind: TypedExprKind::Column(ordinal),
        ty,
    };
    let int_keys = |l: usize, r: usize| {
        vec![HashKey {
            left: col(l, ColumnType::Int),
            right: col(r, ColumnType::Int),
        }]
    };

    // Gate fires: one key, bare Int columns (SMALLINT/BIGINT are Int-physical too).
    let rows: Vec<Row> = vec![
        vec![Value::Int(1), Value::Int(10)],
        vec![Value::Int(2), Value::Null],
        vec![Value::Int(3), Value::Int(10)],
        vec![Value::Int(4), Value::Int(7)],
    ];
    let fired = JoinIndex::build_right(&rows, &int_keys(1, 3), 2).unwrap();
    assert!(matches!(fired, JoinIndex::Int { .. }));
    let smallint = vec![HashKey {
        left: col(1, ColumnType::SmallInt),
        right: col(3, ColumnType::BigInt),
    }];
    assert!(matches!(
        JoinIndex::build_right(&rows, &smallint, 2).unwrap(),
        JoinIndex::Int { .. }
    ));

    // Gate refuses: Text key, NUMERIC key (decimal canonicalization), two keys, non-column expr.
    let text_keys = vec![HashKey {
        left: col(1, ColumnType::Text),
        right: col(3, ColumnType::Text),
    }];
    assert!(matches!(
        JoinIndex::build_right(&rows, &text_keys, 2).unwrap(),
        JoinIndex::Generic(_)
    ));
    let numeric = ColumnType::Numeric {
        precision: 10,
        scale: 2,
    };
    let numeric_keys = vec![HashKey {
        left: col(1, numeric),
        right: col(3, numeric),
    }];
    assert!(matches!(
        JoinIndex::build_right(&rows, &numeric_keys, 2).unwrap(),
        JoinIndex::Generic(_)
    ));
    let two = vec![int_keys(0, 2).remove(0), int_keys(1, 3).remove(0)];
    assert!(matches!(
        JoinIndex::build_right(&rows, &two, 2).unwrap(),
        JoinIndex::Generic(_)
    ));
    let literal_key = vec![HashKey {
        left: TypedExpr {
            kind: TypedExprKind::Literal(Value::Int(1)),
            ty: ColumnType::Int,
        },
        right: col(3, ColumnType::Int),
    }];
    assert!(matches!(
        JoinIndex::build_right(&rows, &literal_key, 2).unwrap(),
        JoinIndex::Generic(_)
    ));

    // Probe equivalence, both directions, against the generic index over the same data:
    // duplicates keep identical index lists, NULL and absent keys match nothing.
    let keys = int_keys(1, 3);
    let left_probes: Vec<Row> = vec![
        vec![Value::Int(9), Value::Int(10)], // two matches
        vec![Value::Int(9), Value::Int(7)],  // one match
        vec![Value::Int(9), Value::Int(99)], // no match
        vec![Value::Int(9), Value::Null],    // NULL never matches
    ];
    let int_right = JoinIndex::build_right(&rows, &keys, 2).unwrap();
    let generic_right = JoinIndex::Generic(build_right_index(&rows, &keys, 2).unwrap());
    for probe in &left_probes {
        assert_eq!(
            int_right.probe_left(&keys, probe).unwrap(),
            generic_right.probe_left(&keys, probe).unwrap(),
            "probe_left diverged on {probe:?}"
        );
    }
    let int_left = JoinIndex::build_left(&rows, &keys, 2).unwrap();
    let generic_left = JoinIndex::Generic(build_left_index(&rows, &keys).unwrap());
    let mut padded_a: Row = vec![Value::Null; 2];
    let mut padded_b: Row = vec![Value::Null; 2];
    for probe in &left_probes {
        assert_eq!(
            int_left
                .probe_right(&keys, probe, 2, &mut padded_a)
                .unwrap(),
            generic_left
                .probe_right(&keys, probe, 2, &mut padded_b)
                .unwrap(),
            "probe_right diverged on {probe:?}"
        );
    }
}

/// Pin: the parallel grouped aggregate must be **bit-identical** to the sequential
/// vectorized fold and the row path — same rows, same first-seen emission order — across
/// multi-chunk inputs (several dealing rounds over ≥2 workers), NULL group keys, NULL values,
/// multi-column keys, and repeated runs (determinism). Shapes the parallel gate refuses (AVG)
/// must still return correct results through the sequential fallback with the force flag on.
#[test]
fn parallel_grouped_aggregate_matches_sequential_bit_for_bit() {
    let engine = MockEngine::new();
    run("CREATE TABLE m (k INT, txt TEXT, v INT)", &engine).unwrap();
    // ~3.5k rows spread over several 1024-row chunks; NULLs in keys and values; negatives.
    for start in (0..3500).step_by(500) {
        let values = (start..start + 500)
            .map(|i: i64| {
                let k = if i % 13 == 0 {
                    "NULL".to_owned()
                } else {
                    (i * 37 % 11).to_string()
                };
                let t = if i % 17 == 0 {
                    "NULL".to_owned()
                } else {
                    format!("'tag{}'", i % 7)
                };
                let v = if i % 7 == 0 {
                    "NULL".to_owned()
                } else {
                    (i % 97 - 48).to_string()
                };
                format!("({k},{t},{v})")
            })
            .collect::<Vec<_>>()
            .join(",");
        run(&format!("INSERT INTO m VALUES {values}"), &engine).unwrap();
    }
    let queries = [
        "SELECT k, COUNT(*), COUNT(v), SUM(v), MIN(v), MAX(v) FROM m GROUP BY k",
        "SELECT txt, COUNT(*), MIN(txt), MAX(v) FROM m GROUP BY txt",
        "SELECT k, txt, SUM(v), COUNT(*) FROM m GROUP BY k, txt",
        // ORDER BY above the aggregate: the Sort keys reference the synthesized row via
        // AggregateRefs, rewritten to columns like the projection (key and aggregate order).
        "SELECT k, COUNT(*), SUM(v) FROM m GROUP BY k ORDER BY k",
        "SELECT k, COUNT(*) FROM m GROUP BY k ORDER BY COUNT(*), k LIMIT 5",
        // AVG is outside the mergeable gate: with the force flag on it must fall back to the
        // sequential fold and still match.
        "SELECT k, AVG(v) FROM m GROUP BY k",
    ];
    for sql in queries {
        let row_path = rows_of(run(sql, &engine).unwrap());
        let sequential = {
            let _v = crate::vectorized::scope(true);
            let _p = crate::vectorized::parallel_scope(false);
            rows_of(run(sql, &engine).unwrap())
        };
        let (parallel, parallel_again, folds) = {
            let _v = crate::vectorized::scope(true);
            let _p = crate::vectorized::parallel_scope(true);
            let before = crate::vectorized::fold_count();
            let a = rows_of(run(sql, &engine).unwrap());
            let b = rows_of(run(sql, &engine).unwrap());
            (a, b, crate::vectorized::fold_count() - before)
        };
        // AVG is refused by the mergeable gate; every other query must actually run parallel
        // (a silent fallback would make this pin vacuous).
        if sql.contains("AVG") {
            assert_eq!(folds, 0, "AVG must fall back sequentially for `{sql}`");
        } else {
            assert_eq!(folds, 2, "parallel fold did not fire for `{sql}`");
        }
        assert_eq!(parallel, sequential, "parallel vs sequential for `{sql}`");
        assert_eq!(parallel, row_path, "parallel vs row path for `{sql}`");
        assert_eq!(
            parallel, parallel_again,
            "nondeterministic rerun for `{sql}`"
        );
    }
}

/// Once silently wrong: with an ORDER BY and no explicit frame, the
/// default window frame is `RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW` — so
/// `LAST_VALUE` runs through the current peer group (not "last of partition") and
/// `NTH_VALUE(v, n)` is NULL until the frame holds `n` rows. Ties share a frame end (peers);
/// an explicit frame and the no-ORDER-BY whole-partition default stay as they were.
#[test]
fn window_default_frame_runs_through_current_peer_group() {
    use Value::{Int, Null};
    let engine = MockEngine::new();
    run("CREATE TABLE w (id INT, v INT)", &engine).unwrap();
    run("INSERT INTO w VALUES (1,10),(2,20),(3,30)", &engine).unwrap();
    let rows = |sql: &str| rows_of(run(sql, &engine).unwrap()).1;

    // Running LAST_VALUE: each row is its own frame end (unique keys).
    assert_eq!(
        rows("SELECT id, LAST_VALUE(v) OVER (ORDER BY id) FROM w ORDER BY id"),
        vec![
            vec![Int(1), Int(10)],
            vec![Int(2), Int(20)],
            vec![Int(3), Int(30)],
        ]
    );
    // NTH_VALUE(2): NULL while the frame holds fewer than 2 rows.
    assert_eq!(
        rows("SELECT id, NTH_VALUE(v, 2) OVER (ORDER BY id) FROM w ORDER BY id"),
        vec![
            vec![Int(1), Null],
            vec![Int(2), Int(20)],
            vec![Int(3), Int(20)],
        ]
    );
    // FIRST_VALUE was already right (frame start is partition start either way).
    assert_eq!(
        rows("SELECT id, FIRST_VALUE(v) OVER (ORDER BY id) FROM w ORDER BY id"),
        vec![
            vec![Int(1), Int(10)],
            vec![Int(2), Int(10)],
            vec![Int(3), Int(10)],
        ]
    );
    // An explicit frame overrides the default exactly as before.
    assert_eq!(
        rows(
            "SELECT id, LAST_VALUE(v) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING               AND UNBOUNDED FOLLOWING) FROM w ORDER BY id"
        ),
        vec![
            vec![Int(1), Int(30)],
            vec![Int(2), Int(30)],
            vec![Int(3), Int(30)],
        ]
    );
    // No ORDER BY: every row is a peer, the default frame is the whole partition.
    assert_eq!(
        rows("SELECT id, LAST_VALUE(v) OVER () FROM w ORDER BY id"),
        vec![
            vec![Int(1), Int(30)],
            vec![Int(2), Int(30)],
            vec![Int(3), Int(30)],
        ]
    );

    // Ties: peers share the frame end — both id=2 rows see the last peer of their group.
    run("CREATE TABLE t2 (k INT, v INT)", &engine).unwrap();
    run("INSERT INTO t2 VALUES (1,10),(2,20),(2,25),(3,30)", &engine).unwrap();
    assert_eq!(
        rows("SELECT k, LAST_VALUE(v) OVER (ORDER BY k) FROM t2 ORDER BY k, v"),
        vec![
            vec![Int(1), Int(10)],
            vec![Int(2), Int(25)],
            vec![Int(2), Int(25)],
            vec![Int(3), Int(30)],
        ]
    );
}

/// Pins: the parallel fold now covers a pushed-down thread-pure WHERE (SIMD-shape and
/// complex predicates alike — survivors keep their global positions, so first-seen order stays
/// bit-identical) and scalar aggregates (one merged group; one row even over an empty or
/// fully-filtered input). An impure predicate (`random()`) must fall back sequentially — and
/// still return correct rows.
#[test]
fn parallel_filtered_and_scalar_aggregate_match_sequential() {
    let engine = MockEngine::new();
    run("CREATE TABLE f (k INT, v INT)", &engine).unwrap();
    for start in (0..3000_i64).step_by(500) {
        let values = (start..start + 500)
            .map(|i| {
                let v = if i % 11 == 0 {
                    "NULL".to_owned()
                } else {
                    (i % 89 - 44).to_string()
                };
                format!("({},{v})", i % 7)
            })
            .collect::<Vec<_>>()
            .join(",");
        run(&format!("INSERT INTO f VALUES {values}"), &engine).unwrap();
    }
    run("CREATE TABLE empty_f (k INT, v INT)", &engine).unwrap();
    let fires = [
        // SIMD-shape predicate (column <cmp> literal).
        "SELECT k, COUNT(*), SUM(v), MIN(v), MAX(v) FROM f WHERE v > 3 GROUP BY k",
        // Complex (non-SIMD) but thread-pure predicate.
        "SELECT k, COUNT(*), SUM(v) FROM f WHERE v > -20 AND k < 6 GROUP BY k ORDER BY k",
        // Predicate dropping every row: zero groups.
        "SELECT k, COUNT(*) FROM f WHERE v > 1000 GROUP BY k",
        // Scalar aggregates: bare, filtered, and over an empty table (one row, COUNT 0).
        "SELECT COUNT(*), COUNT(v), SUM(v), MIN(v), MAX(v) FROM f",
        "SELECT COUNT(*), SUM(v) FROM f WHERE v > 3",
        "SELECT COUNT(*), SUM(v), MIN(v) FROM empty_f",
    ];
    for sql in fires {
        let row_path = rows_of(run(sql, &engine).unwrap());
        let (parallel, folds) = {
            let _v = crate::vectorized::scope(true);
            let _p = crate::vectorized::parallel_scope(true);
            let before = crate::vectorized::fold_count();
            let rows = rows_of(run(sql, &engine).unwrap());
            (rows, crate::vectorized::fold_count() - before)
        };
        assert_eq!(folds, 1, "parallel fold did not fire for `{sql}`");
        assert_eq!(parallel, row_path, "parallel vs row path for `{sql}`");
    }
    // An impure predicate (random() is thread-local RNG) must refuse the parallel fold and
    // still produce a correct result through the sequential paths.
    let sql = "SELECT k, COUNT(*) FROM f WHERE v > random() * 0 - 1 GROUP BY k";
    let row_path = rows_of(run(sql, &engine).unwrap());
    let (sequential, folds) = {
        let _v = crate::vectorized::scope(true);
        let _p = crate::vectorized::parallel_scope(true);
        let before = crate::vectorized::fold_count();
        let rows = rows_of(run(sql, &engine).unwrap());
        (rows, crate::vectorized::fold_count() - before)
    };
    assert_eq!(folds, 0, "impure predicate must not run on workers");
    assert_eq!(sequential, row_path, "fallback mismatch for `{sql}`");
}

/// SQL-surface batch (user directive "impl sintaks yang belum"): `SUBSTRING(s FOR n)` defaults
/// its start to 1; `CREATE [MATERIALIZED] VIEW IF NOT EXISTS` is accepted (no-op contract
/// pinned end-to-end in `p11_views/plain.slt`); explicit `UNIQUE ... NULLS DISTINCT` (the
/// default semantic) and `UNIQUE ... NULLS NOT DISTINCT` both parse, and `TRUNCATE ... RESTRICT`
/// is accepted.
#[test]
fn surface_batch_substring_view_if_not_exists_cte_hints() {
    let engine = MockEngine::new();
    run("CREATE TABLE s (t TEXT, v INT)", &engine).unwrap();
    run("INSERT INTO s VALUES ('abcdef', 1), ('xy', 2)", &engine).unwrap();

    // SUBSTRING(s FOR n) == SUBSTRING(s FROM 1 FOR n).
    let (_, rows) = rows_of(
        run(
            "SELECT SUBSTRING(t FOR 3), SUBSTRING(t FROM 1 FOR 3) FROM s ORDER BY v",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(rows[0][0], rows[0][1]);
    assert_eq!(rows[0][0], Value::Text("abc".into()));
    assert_eq!(rows[1][0], Value::Text("xy".into()));

    // CREATE VIEW IF NOT EXISTS: accepted (view reads resolve only through the Session, so
    // the no-op/no-clobber contract is pinned end-to-end in p11_views/plain.slt); combining
    // OR REPLACE with IF NOT EXISTS is refused.
    run(
        "CREATE VIEW IF NOT EXISTS v1 AS SELECT v FROM s WHERE v > 1",
        &engine,
    )
    .unwrap();
    run("CREATE VIEW IF NOT EXISTS s AS SELECT 1", &engine).unwrap(); // table name: no-op
    assert!(
        run(
            "CREATE OR REPLACE VIEW IF NOT EXISTS v1 AS SELECT 1",
            &engine
        )
        .is_err()
    );

    // UNIQUE NULLS DISTINCT = the default semantic; NULLS NOT DISTINCT treats NULL as a single
    // value. Both parse here (enforcement needs the real engine, exercised in
    // p1_ddl/unique_nulls_not_distinct.slt).
    parse("CREATE TABLE u1 (a INT, UNIQUE NULLS DISTINCT (a))").unwrap();
    parse("CREATE TABLE u2 (a INT, UNIQUE NULLS NOT DISTINCT (a))").unwrap();

    // TRUNCATE ... RESTRICT (the default) is accepted; CASCADE now parses too — the SQLLogicTest
    // `truncate_cascade.slt` covers its actual cascading behavior against the real engine.
    run("TRUNCATE TABLE s RESTRICT", &engine).unwrap();
    let (_, rows) = rows_of(run("SELECT COUNT(*) FROM s", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Int(0)]]);
    run("TRUNCATE TABLE s CASCADE", &engine).unwrap();
}

/// Multi-object `DROP <kind> a, b` (internal Batch desugar — atomic within the statement) and
/// `SELECT ... INTO t` (the standard's CTAS spelling, desugared to CREATE TABLE AS).
#[test]
fn surface_batch_multi_drop_and_select_into() {
    let engine = MockEngine::new();
    run("CREATE TABLE d1 (a INT)", &engine).unwrap();
    run("CREATE TABLE d2 (a INT)", &engine).unwrap();
    run("CREATE TABLE d3 (a INT)", &engine).unwrap();

    // Multi-drop removes both; a later reference fails.
    run("DROP TABLE d1, d2", &engine).unwrap();
    assert!(run("SELECT * FROM d1", &engine).is_err());
    assert!(run("SELECT * FROM d2", &engine).is_err());
    let (_, rows) = rows_of(run("SELECT COUNT(*) FROM d3", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Int(0)]]);

    // A missing name mid-list fails the whole statement — atomically: d3 (dropped before the
    // error inside the statement transaction) must survive the rollback.
    assert!(run("DROP TABLE d3, nope", &engine).is_err());
    let (_, rows) = rows_of(run("SELECT COUNT(*) FROM d3", &engine).unwrap());
    assert_eq!(
        rows,
        vec![vec![Value::Int(0)]],
        "failed multi-drop must roll back atomically"
    );
    run("DROP TABLE IF EXISTS d3, nope", &engine).unwrap();
    assert!(run("SELECT * FROM d3", &engine).is_err());

    // SELECT INTO = CTAS: table created with the query's rows; re-INTO the same name errors.
    run("CREATE TABLE src (v INT)", &engine).unwrap();
    run("INSERT INTO src VALUES (1), (2), (3)", &engine).unwrap();
    run("SELECT v * 10 AS w INTO dst FROM src WHERE v > 1", &engine).unwrap();
    let (cols, rows) = rows_of(run("SELECT w FROM dst ORDER BY w", &engine).unwrap());
    assert_eq!(cols, vec!["w"]);
    assert_eq!(rows, vec![vec![Value::Int(20)], vec![Value::Int(30)]]);
    assert!(run("SELECT v INTO dst FROM src", &engine).is_err());
    assert!(parse("SELECT v INTO TEMPORARY t2 FROM src").is_err());
}

/// Gaps: `||`/CONCAT coerce textout-able scalars to text. The two differ on booleans,
/// matching the reference engine: `CONCAT`/`CONCAT_WS` use the type output function (`t`/`f`), while
/// the `||` operator coerces via the text cast (`true`/`false`, like `::text`). A bare JSON
/// number/boolean casts to the numeric/bool target while objects/arrays/strings stay refused;
/// `LENGTH`/`OCTET_LENGTH` over BYTEA count octets, `BIT_LENGTH` 8x.
#[test]
fn concat_coerce_json_scalar_cast_bytea_length() {
    let engine = MockEngine::new();
    let one = |sql: &str| rows_of(run(sql, &engine).unwrap()).1.remove(0).remove(0);

    // The exact reported pins.
    assert_eq!(one("SELECT 'x' || 5"), Value::Text("x5".into()));
    assert_eq!(
        one("SELECT CONCAT('a', 1, TRUE)"),
        Value::Text("a1t".into())
    );
    assert_eq!(one("SELECT 5 || 'x'"), Value::Text("5x".into()));
    assert_eq!(one("SELECT 'v: ' || 1.5"), Value::Text("v: 1.5".into()));
    // `||` coerces via the cast, so a boolean is `false` here (CONCAT above renders it `t`/`f`).
    assert_eq!(one("SELECT 'b=' || FALSE"), Value::Text("b=false".into()));
    assert_eq!(
        one("SELECT CONCAT_WS('-', 'a', 2, NULL, TRUE)"),
        Value::Text("a-2-t".into())
    );
    // NULL stays NULL-strict for `||`, skipped for CONCAT.
    assert_eq!(one("SELECT 'x' || NULL"), Value::Null);
    assert_eq!(
        one("SELECT CONCAT('x', NULL, 'y')"),
        Value::Text("xy".into())
    );
    // CAST keeps its own boolean rendering — the output function differs by design.
    assert_eq!(one("SELECT CAST(TRUE AS TEXT)"), Value::Text("true".into()));

    // The exact reported pin plus kind coverage; non-scalars stay loudly refused.
    assert_eq!(one("SELECT ('[1,2,3]'::jsonb->0)::int"), Value::Int(1));
    assert_eq!(
        one("SELECT ('{\"a\": 2.5}'::jsonb->'a')::float"),
        Value::Float(2.5)
    );
    assert_eq!(one("SELECT ('[true]'::jsonb->0)::bool"), Value::Bool(true));
    assert!(run("SELECT ('[[1]]'::jsonb->0)::int", &engine).is_err());
    assert!(run("SELECT ('[\"5\"]'::jsonb->0)::int", &engine).is_err());
    assert!(run("SELECT ('[null]'::jsonb->0)::int", &engine).is_err());

    // BYTEA length.
    assert_eq!(one(r"SELECT length('\x010203'::bytea)"), Value::Int(3));
    assert_eq!(one(r"SELECT octet_length('\x0102'::bytea)"), Value::Int(2));
    assert_eq!(one(r"SELECT bit_length('\x01'::bytea)"), Value::Int(8));
}

/// A top-level `SELECT` of a fixed-width `CHAR(n)` column blank-pads each value to width `n` for the
/// client (the standard defines the type as fixed width), while the stored and compared form stays
/// stripped: a `||` read of the same column still sees the trimmed value, a subquery projection is
/// never padded, and `octet_length` reports the padded width. NULL stays NULL, not spaces.
#[test]
fn char_n_output_is_blank_padded_only_at_the_top_level() {
    let engine = MockEngine::new();
    run("CREATE TABLE t (v CHAR(5))", &engine).unwrap();
    run("INSERT INTO t VALUES ('ab'), ('abcde'), (NULL)", &engine).unwrap();
    let rows = |sql: &str| rows_of(run(sql, &engine).unwrap()).1;

    // Direct output: a short value gains trailing spaces to width 5, an exact-width one is unchanged,
    // and NULL is preserved.
    assert_eq!(
        rows("SELECT v FROM t ORDER BY v"),
        vec![
            vec![Value::Text("ab   ".into())],
            vec![Value::Text("abcde".into())],
            vec![Value::Null],
        ]
    );
    // `||` still strips the insignificant trailing blanks — the value feeding a text op is the trimmed
    // one, not the padded display.
    assert_eq!(
        rows("SELECT '[' || v || ']' FROM t WHERE v = 'ab'"),
        vec![vec![Value::Text("[ab]".into())]]
    );
    // A subquery projection is analyzed on its own, never through the top-level pad.
    assert_eq!(
        rows("SELECT '[' || (SELECT v FROM t WHERE v = 'ab') || ']'"),
        vec![vec![Value::Text("[ab]".into())]]
    );
    // The padded width is what `octet_length` reports for the column.
    assert_eq!(
        rows("SELECT octet_length(v) FROM t WHERE v = 'ab'"),
        vec![vec![Value::Int(5)]]
    );
}

/// A window function whose argument is itself an aggregate — `sum(count(*)) OVER ()` — computes the
/// inner aggregate per group, then runs the window over the grouped rows (double aggregation). A
/// nested aggregate WITHOUT a window stays rejected, because a plain aggregate's argument may not
/// itself be an aggregate.
#[test]
fn aggregate_as_window_function_argument() {
    let engine = MockEngine::new();
    run("CREATE TABLE t (id INT, v INT)", &engine).unwrap();
    run("INSERT INTO t VALUES (1, 2), (1, 5), (2, 3)", &engine).unwrap();
    let rows = |sql: &str| rows_of(run(sql, &engine).unwrap()).1;

    // Per group: count(*) = {2, 1}; the window sums the two grouped rows to 3, repeated per row.
    // A count is a BIGINT and so is a SUM of INT, so the window's SUM of either is a NUMERIC.
    let numeric = |n: i64| Value::Numeric(crate::numeric::Decimal::from_i64(n));
    assert_eq!(
        rows("SELECT sum(count(*)) OVER () FROM t GROUP BY id"),
        vec![vec![numeric(3)], vec![numeric(3)]]
    );
    // Per group: sum(v) = {7, 3}; the window sums them to 10.
    assert_eq!(
        rows("SELECT sum(sum(v)) OVER () FROM t GROUP BY id"),
        vec![vec![numeric(10)], vec![numeric(10)]]
    );
    // A nested aggregate with no window is still rejected — the plain-aggregate rule is unchanged.
    assert!(run("SELECT sum(count(*)) FROM t GROUP BY id", &engine).is_err());
}

/// NusaScript foundation for a `CREATE FUNCTION` body: a function body's `RETURN expr` yields a value,
/// coerced to the declared return type; a `RETURN` reachable through control flow works; and a body
/// that never returns a value is an error (a function must return one). This drives `run_function_block`
/// directly — the runtime invocation from a query is a later increment.
#[test]
fn nusascript_function_body_returns_a_value_or_errors() {
    let engine = MockEngine::new();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let run_fn = |body: &str, args: &[Value], ret: ColumnType| {
        let block = crate::parser::parse_script(body).unwrap();
        super::script::run_function_block(&block, args, &[], &engine, txn, ret)
    };

    // `RETURN expr` yields the value, coerced to the declared return type.
    assert_eq!(
        run_fn(
            "BEGIN RETURN $1 + 1; END",
            &[Value::Int(41)],
            ColumnType::Int
        )
        .unwrap(),
        Value::Int(42)
    );
    // A `RETURN` reached through control flow (inside an IF).
    assert_eq!(
        run_fn(
            "BEGIN IF $1 > 0 THEN RETURN 'pos'; ELSE RETURN 'neg'; END IF; END",
            &[Value::Int(5)],
            ColumnType::Text,
        )
        .unwrap(),
        Value::Text("pos".into())
    );
    // Falling off the end without returning a value is an error.
    assert!(run_fn("BEGIN DECLARE x INT DEFAULT 1; END", &[], ColumnType::Int).is_err());
    // A bare `RETURN` (no value) in a function is likewise an error.
    assert!(run_fn("BEGIN RETURN; END", &[], ColumnType::Int).is_err());
}

/// A date string whose fields are well-shaped `YYYY-MM-DD` but out of the calendar range
/// (Feb 30, month 13, day 99) is a field-overflow (22008), distinct from a mis-shaped
/// literal that is an invalid-format error (22007). The reference engine draws the same line.
#[test]
fn out_of_range_date_reports_field_overflow_not_bad_format() {
    let engine = MockEngine::new();

    for sql in [
        "SELECT DATE '2023-02-30'",
        "SELECT DATE '2023-13-01'",
        "SELECT '2023-02-30'::date",
        "SELECT CAST('2023-02-30' AS date)",
    ] {
        let err = run(sql, &engine).unwrap_err();
        assert_eq!(
            err.sqlstate(),
            "22008",
            "expected field-overflow for {sql}: {err}"
        );
    }

    for sql in ["SELECT DATE 'abc'", "SELECT '2023-02'::date"] {
        let err = run(sql, &engine).unwrap_err();
        assert_eq!(
            err.sqlstate(),
            "22007",
            "expected bad-format for {sql}: {err}"
        );
    }

    // A real leap day still parses (epoch day 19782, oracle-checked).
    let one = |sql: &str| rows_of(run(sql, &engine).unwrap()).1.remove(0).remove(0);
    assert_eq!(one("SELECT DATE '2024-02-29'"), Value::Date(19782));
}

/// A character value longer than its column's declared `VARCHAR(n)`/`CHAR(n)` length is a
/// string-data-right-truncation (22001) — unless the overflow is all trailing blanks, which is
/// truncated to the limit and stored. The reference engine draws the same line.
#[test]
fn char_length_overflow_is_string_truncation_or_blank_trimmed() {
    let engine = MockEngine::new();
    run("CREATE TABLE cv (v VARCHAR(5))", &engine).unwrap();
    run("CREATE TABLE ck (k CHAR(3))", &engine).unwrap();

    // Non-blank overflow -> 22001 for both varchar and char.
    let e = run("INSERT INTO cv VALUES ('abcdef')", &engine).unwrap_err();
    assert_eq!(e.sqlstate(), "22001", "varchar overflow: {e}");
    let e = run("INSERT INTO ck VALUES ('abcd')", &engine).unwrap_err();
    assert_eq!(e.sqlstate(), "22001", "char overflow: {e}");

    // An UPDATE that would overflow is rejected the same way.
    run("INSERT INTO cv VALUES ('ok')", &engine).unwrap();
    let e = run("UPDATE cv SET v = 'waytoolong' WHERE v = 'ok'", &engine).unwrap_err();
    assert_eq!(e.sqlstate(), "22001", "update overflow: {e}");

    // Blank-only overflow is accepted: varchar truncates to the limit (keeps its remaining blanks),
    // char stores its canonical blank-stripped form. Values at/under the limit are untouched.
    run("DELETE FROM cv", &engine).unwrap();
    run("INSERT INTO cv VALUES ('abcde  '), ('abc')", &engine).unwrap();
    run("INSERT INTO ck VALUES ('ab   '), ('xy')", &engine).unwrap();

    let v: Vec<String> = rows_of(run("SELECT v FROM cv ORDER BY v", &engine).unwrap())
        .1
        .into_iter()
        .map(|mut r| match r.remove(0) {
            Value::Text(s) => s,
            other => panic!("expected text, got {other:?}"),
        })
        .collect();
    assert_eq!(v, vec!["abc".to_owned(), "abcde".to_owned()]);

    // CHAR is blank-padded: both stored values are their canonical (trimmed) form.
    let lens = rows_of(run("SELECT length(k) FROM ck ORDER BY k", &engine).unwrap()).1;
    assert_eq!(lens, vec![vec![Value::Int(2)], vec![Value::Int(2)]]);
}

/// A `DELETE ... RETURNING` CTE, the archive-then-remove pattern,
/// runs once, its returned rows form the relation, and the deletion is real. INSERT/UPDATE
/// CTEs already worked; DELETE was rejected only because a stale parser comment predated the
/// vendored parser gaining the variant.
#[test]
fn delete_returning_cte() {
    let engine = MockEngine::new();
    run("CREATE TABLE live (id INT, v INT)", &engine).unwrap();
    run("INSERT INTO live VALUES (1, 10), (2, 20), (3, 30)", &engine).unwrap();

    // The exact reported shape: the deleted rows form the CTE relation, and the deletion is real.
    let sql = "WITH d AS (DELETE FROM live WHERE v >= 20 RETURNING id, v) \
               SELECT id, v FROM d ORDER BY id";
    let (_, rows) = rows_of(run(sql, &engine).unwrap());
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(2), Value::Int(20)],
            vec![Value::Int(3), Value::Int(30)],
        ]
    );
    let (_, live) = rows_of(run("SELECT id FROM live", &engine).unwrap());
    assert_eq!(live, vec![vec![Value::Int(1)]], "deletion must be real");

    // Aggregation over the relation works; RETURNING stays required.
    let (_, rows) = rows_of(
        run(
            "WITH d AS (DELETE FROM live RETURNING id) SELECT COUNT(*) FROM d",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
    assert!(run("WITH d AS (DELETE FROM live) SELECT 1", &engine).is_err());
}

/// A WITH prefix on a top-level `INSERT ... SELECT`, completing the
/// archive-then-remove pattern end-to-end: the DELETE's RETURNING rows flow through the CTE
/// into the INSERT, the deletion is real, and the archive receives exactly those rows.
#[test]
fn with_prefix_on_insert() {
    let engine = MockEngine::new();
    run("CREATE TABLE live2 (id INT, v INT)", &engine).unwrap();
    run("CREATE TABLE archive2 (id INT, v INT)", &engine).unwrap();
    run(
        "INSERT INTO live2 VALUES (1, 10), (2, 20), (3, 30)",
        &engine,
    )
    .unwrap();

    run(
        "WITH m AS (DELETE FROM live2 WHERE v >= 20 RETURNING id, v) \
         INSERT INTO archive2 SELECT id, v FROM m",
        &engine,
    )
    .unwrap();
    let (_, live) = rows_of(run("SELECT id FROM live2", &engine).unwrap());
    assert_eq!(live, vec![vec![Value::Int(1)]], "deletion must be real");
    let (_, archived) = rows_of(run("SELECT id, v FROM archive2 ORDER BY id", &engine).unwrap());
    assert_eq!(
        archived,
        vec![
            vec![Value::Int(2), Value::Int(20)],
            vec![Value::Int(3), Value::Int(30)],
        ]
    );

    // A plain (read-only) CTE prefix works too.
    run(
        "WITH src AS (SELECT 9 AS id, 90 AS v) INSERT INTO archive2 SELECT id, v FROM src",
        &engine,
    )
    .unwrap();
    let (_, n) = rows_of(run("SELECT COUNT(*) FROM archive2", &engine).unwrap());
    assert_eq!(n, vec![vec![Value::Int(3)]]);

    // The unwired shapes stay loud: WITH on UPDATE/DELETE, WITH onto a VALUES-source INSERT.
    assert!(run("WITH c AS (SELECT 1) UPDATE live2 SET v = 0", &engine).is_err());
    assert!(run("WITH c AS (SELECT 1) DELETE FROM live2", &engine).is_err());
    assert!(
        run(
            "WITH c AS (SELECT 1) INSERT INTO archive2 VALUES (5, 50)",
            &engine
        )
        .is_err()
    );
}

/// Gaps: `TIME ± INTERVAL` wraps within the 24-hour clock using the interval's sub-day
/// microseconds (whole days/months contribute nothing to a clock time), `TIME - TIME` is the
/// signed elapsed INTERVAL; and a set operation's described
/// column type is the branches' UNIFIED type, not the leftmost leaf's
/// (`1 UNION 2.5` is a NUMERIC column, top-level and as a derived table).
#[test]
fn time_interval_arith_and_union_type_unify() {
    let engine = MockEngine::new();
    let one = |sql: &str| rows_of(run(sql, &engine).unwrap()).1.remove(0).remove(0);

    // The exact reported case: 23:00 + 2h wraps to 01:00.
    assert_eq!(
        one("SELECT (TIME '23:00' + INTERVAL '2 hours')::text"),
        Value::Text("01:00:00".into())
    );
    assert_eq!(
        one("SELECT (TIME '01:00' - INTERVAL '2 hours')::text"),
        Value::Text("23:00:00".into())
    );
    // A whole-day component contributes nothing to a clock time.
    assert_eq!(
        one("SELECT (TIME '01:00' + INTERVAL '1 day 2 hours')::text"),
        Value::Text("03:00:00".into())
    );
    // A pathologically large interval must not overflow: the sub-day reduction
    // happens before the add, so the wrapped clock time is exact — never panic, never garbage.
    assert_eq!(
        one("SELECT (TIME '12:00' + INTERVAL '9223372036854 seconds')::text"),
        {
            let sub_day = 9_223_372_036_854_i64 * 1_000_000 % (24 * 3600 * 1_000_000);
            let total = (12 * 3600 * 1_000_000 + sub_day) % (24 * 3600 * 1_000_000);
            let (h, m, sec) = (
                total / 3_600_000_000,
                total / 60_000_000 % 60,
                total / 1_000_000 % 60,
            );
            Value::Text(format!("{h:02}:{m:02}:{sec:02}"))
        }
    );

    // Commutative plus; TIME - TIME = signed INTERVAL.
    assert_eq!(
        one("SELECT (INTERVAL '30 minutes' + TIME '10:00')::text"),
        Value::Text("10:30:00".into())
    );
    assert_eq!(
        one("SELECT (TIME '10:30' - TIME '10:00')::text"),
        Value::Text("00:30:00".into())
    );

    // UNION type unification: the described column is NUMERIC, top-level and derived.
    let logical = analyze(parse("SELECT 1 UNION SELECT 2.5").unwrap(), &engine).unwrap();
    let types = describe_column_types(&plan(logical));
    assert!(
        matches!(types.as_slice(), [ColumnType::Numeric { .. }]),
        "got {types:?}"
    );
    let (_, rows) = rows_of(
        run(
            "SELECT SUM(x) FROM (SELECT 1 AS x UNION SELECT 2.5) t",
            &engine,
        )
        .unwrap(),
    );
    assert_eq!(rows.len(), 1); // a NUMERIC-typed sum over the unified column analyzes and runs
}

/// Gaps: `substring(s FROM 'pattern')` is the POSIX-regex form (
/// first capture group when present, whole first match otherwise, NULL on no match; the
/// positional INT form is untouched), and an untyped `NULL` types from context under `NOT`
/// and as an `IN` probe (both evaluate to NULL, three-valued).
#[test]
fn substring_regex_and_null_type_infer() {
    let engine = MockEngine::new();
    let one = |sql: &str| rows_of(run(sql, &engine).unwrap()).1.remove(0).remove(0);

    // The exact reported cases: whole match without groups, first capture group with one.
    assert_eq!(
        one("SELECT substring('foobar' FROM 'o.b')"),
        Value::Text("oob".into())
    );
    assert_eq!(
        one("SELECT substring('foobar' FROM 'o(.)b')"),
        Value::Text("o".into())
    );
    // No match → NULL; the positional form still slices by character position.
    assert_eq!(one("SELECT substring('foobar' FROM 'xyz')"), Value::Null);
    assert_eq!(
        one("SELECT substring('foobar' FROM 2 FOR 3)"),
        Value::Text("oob".into())
    );
    // The SIMILAR-TO escape form (all-TEXT, 3 args) stays a loud reject.
    assert!(run("SELECT substring('foobar' FROM 'o.b' FOR '#')", &engine).is_err());
    // A malformed pattern is a loud error, not NULL.
    assert!(run("SELECT substring('foobar' FROM '(unclosed')", &engine).is_err());

    // NOT NULL is NULL (three-valued), and so is NULL IN (1, 2) / NULL NOT IN (1, 2).
    assert_eq!(one("SELECT NOT NULL"), Value::Null);
    assert_eq!(one("SELECT NULL IN (1, 2)"), Value::Null);
    assert_eq!(one("SELECT NULL NOT IN (1, 2)"), Value::Null);
    // NOT over a non-BOOL operand is still rejected.
    assert!(run("SELECT NOT 'abc'", &engine).is_err());
}

/// The vector-index catalog `def` gained a metric field after indexes had already shipped. A def
/// written before it existed carries three fields and must still load — as cosine, the only metric
/// those indexes were ever built under. Rejecting it would make an existing index invisible to
/// `DROP TABLE` cleanup and to catalog introspection.
#[test]
fn a_vector_index_def_written_before_metrics_reads_as_cosine() {
    assert_eq!(
        super::parse_vector_index_def("items\t1\t3"),
        Some((
            "public".to_owned(),
            "items".to_owned(),
            1,
            3,
            crate::hnsw::Metric::Cosine
        ))
    );
    // A def that names a metric round-trips it.
    assert_eq!(
        super::parse_vector_index_def("items\t1\t3\tvector_l2_ops"),
        Some((
            "public".to_owned(),
            "items".to_owned(),
            1,
            3,
            crate::hnsw::Metric::L2
        ))
    );
    // An unrecognized class is not quietly treated as the default.
    assert_eq!(super::parse_vector_index_def("items\t1\t3\tnope"), None);
    // A fifth field names the schema of a table outside the default one, and the encoder writes it
    // only then, so a def an earlier release reads back is unchanged for the default schema.
    assert_eq!(
        super::parse_vector_index_def("items\t1\t3\tvector_l2_ops\tapp"),
        Some((
            "app".to_owned(),
            "items".to_owned(),
            1,
            3,
            crate::hnsw::Metric::L2
        ))
    );
    assert_eq!(
        super::encode_vector_index_def("public", "items", 1, 3, crate::hnsw::Metric::L2),
        "items\t1\t3\tvector_l2_ops"
    );
    assert_eq!(
        super::encode_vector_index_def("app", "items", 1, 3, crate::hnsw::Metric::L2),
        "items\t1\t3\tvector_l2_ops\tapp"
    );
    // Nor is a def carrying a field this build does not know about: reading it as if the field were
    // absent would silently drop whatever a later build meant by it.
    assert_eq!(
        super::parse_vector_index_def("items\t1\t3\tvector_l2_ops\tapp\textra"),
        None
    );
}

/// A vector index serves the table it was declared on and no other: a table of the same name in
/// another schema, with the same column and distance, finds none.
#[test]
fn a_vector_index_is_found_for_its_own_table_only() {
    struct Cat<'a>(&'a nusadb_btree::BtreeEngine);
    impl Catalog for Cat<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            StorageEngine::lookup_table(self.0, name).map_err(Error::from)
        }
        fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
            StorageEngine::lookup_table_in(self.0, schema, name).map_err(Error::from)
        }
    }
    let engine = nusadb_btree::BtreeEngine::new();
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE docs (id INT, emb VECTOR(3))",
        "CREATE TABLE app.docs (id INT, emb VECTOR(3))",
        "CREATE INDEX app_docs_emb ON app.docs USING hnsw (emb vector_l2_ops)",
    ] {
        let logical = analyze(parse(sql).unwrap(), &Cat(&engine)).unwrap();
        execute(plan(logical), &engine).unwrap();
    }
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let found = |schema: &str| {
        let table = engine
            .lookup_table_as_of_in(txn, schema, "docs")
            .unwrap()
            .unwrap();
        super::vector_index_for_column(&engine, txn, &table, 1, crate::hnsw::Metric::L2)
            .unwrap()
            .map(|entry| entry.name)
    };
    assert_eq!(found("public"), None);
    assert_eq!(found("app").as_deref(), Some("app_docs_emb"));
    engine.commit(txn).unwrap();
}

/// The rename guard's table matcher tells a name qualified with the table's schema from one
/// qualified with another and from a bare one, whatever the quoting and case.
#[test]
fn sql_mentions_table_tells_the_schema_of_each_mention() {
    use super::ddl::sql_mentions_table as m;
    assert_eq!(m("SELECT a FROM app.ta", "app", "ta"), (true, false));
    assert_eq!(m("SELECT a FROM APP.\"TA\"", "app", "ta"), (true, false));
    assert_eq!(
        m("SELECT a FROM \"my app\".ta", "my app", "ta"),
        (true, false)
    );
    assert_eq!(m("SELECT a FROM public.ta", "app", "ta"), (false, false));
    assert_eq!(m("SELECT a FROM ta", "app", "ta"), (false, true));
    assert_eq!(
        m("SELECT a FROM public.ta JOIN app.ta USING (a)", "app", "ta"),
        (true, false)
    );
    assert_eq!(
        m("SELECT a FROM tab, x.ta_old", "app", "ta"),
        (false, false)
    );
    // A string literal counts, as for a column.
    assert_eq!(m("SELECT 'ta'", "app", "ta"), (false, true));
}

/// The rename guard's whole-identifier matcher: it errs toward matching (a string literal counts),
/// never matches inside a longer name, and folds the full character set — a predicate is stored as
/// written while a column name is folded, so `CHECK (B > 0)` and a non-ASCII `CAFÉ` both refer to
/// their lower-case columns.
#[test]
fn sql_mentions_column_is_whole_word_and_case_insensitive() {
    use super::ddl::sql_mentions_column as m;
    assert!(m("b > 0", "b"));
    assert!(m("B > 0", "b"));
    assert!(m("\"b\" > 0", "b"));
    assert!(m("t.b > 0", "b"));
    assert!(m("(b)>0", "b"));
    assert!(m("CAFÉ > 0", "café"));
    // Never part of a longer identifier, from either side.
    assert!(!m("bb > 0", "b"));
    assert!(!m("ab > 0", "b"));
    assert!(!m("b2 > 0", "b"));
    // A prefix match must not be salvaged from the longer identifier's tail.
    assert!(m("bb > 0 AND b > 0", "b"));
    assert!(!m("bb > bb", "b"));
    // Errs toward matching: a string literal counts, which only over-refuses.
    assert!(m("a <> 'b'", "b"));
}

/// A catalog row written before the schema column still reads, and reads the way the migration
/// documents.
///
/// The three catalogs gained a schema column to stop one row answering for same-named tables in
/// different namespaces. Rows written before it exist and cannot be re-derived — the name they
/// recorded does not say which namespace it meant — so each catalog resolves that ambiguity
/// deliberately, and this pins the resolution rather than leaving it to a comment.
///
/// Legacy rows are built here the only way they can be: encoded at the old width and inserted
/// straight into the catalog table, which is exactly what the previous code left behind.
#[test]
fn a_pre_schema_catalog_row_still_reads() {
    use nusadb_btree::BtreeEngine;

    use super::row;
    use super::{RLS_CATALOG_SCHEMA_LEGACY, lookup_policies_for, rls_table_enabled};

    let engine = BtreeEngine::new();
    let txn = engine.begin(IsolationLevel::default()).unwrap();

    // An RLS marker at the old single-column width.
    let def = TableDef {
        schema: "public".to_owned(),
        name: "nusadb_rls".to_owned(),
        columns: vec![nusadb_core::engine::ColumnDef {
            name: "table".to_owned(),
            ty: ColumnType::Text,
            nullable: false,
        }],
    };
    let cat = engine.create_table(txn, &def).unwrap();
    let bytes = row::encode(
        &[Value::Text("ledger".to_owned())],
        &RLS_CATALOG_SCHEMA_LEGACY,
    )
    .unwrap();
    engine.insert(txn, cat, &bytes).unwrap();

    // Reading matches any namespace, so a table protected before the upgrade stays protected.
    // Erring the other way would silently switch row-level security off.
    assert!(rls_table_enabled(&engine, txn, "public", "ledger").unwrap());
    assert!(rls_table_enabled(&engine, txn, "vault", "ledger").unwrap());
    assert!(!rls_table_enabled(&engine, txn, "public", "other").unwrap());

    // Clearing is the opposite: only the default namespace may retire a legacy marker, or dropping
    // `app.ledger` would unprotect `public.ledger` through the row this migration is about.
    assert!(!super::clear_rls_marker(&engine, txn, "vault", "ledger").unwrap());
    assert!(rls_table_enabled(&engine, txn, "vault", "ledger").unwrap());
    assert!(super::clear_rls_marker(&engine, txn, "public", "ledger").unwrap());
    assert!(!rls_table_enabled(&engine, txn, "public", "ledger").unwrap());

    // A policy row at the old seven-column width reads as belonging to the default namespace,
    // which is provable rather than assumed: `CREATE POLICY` resolved its table through a
    // public-only lookup, so no other namespace could have written one.
    let cols: Vec<nusadb_core::engine::ColumnDef> = [
        "table",
        "name",
        "command",
        "roles",
        "using",
        "check",
        "permissive",
    ]
    .into_iter()
    .map(|name| nusadb_core::engine::ColumnDef {
        name: name.to_owned(),
        ty: ColumnType::Text,
        nullable: false,
    })
    .collect();
    let pcat = engine
        .create_table(
            txn,
            &TableDef {
                schema: "public".to_owned(),
                name: "nusadb_policies".to_owned(),
                columns: cols,
            },
        )
        .unwrap();
    let legacy_policy: Vec<Value> = ["ledger", "p", "all", "", "true", "", "t"]
        .into_iter()
        .map(|s| Value::Text(s.to_owned()))
        .collect();
    let bytes = row::encode(&legacy_policy, &super::POLICY_CATALOG_SCHEMA_LEGACY).unwrap();
    engine.insert(txn, pcat, &bytes).unwrap();

    assert_eq!(
        lookup_policies_for(&engine, txn, "public", "ledger")
            .unwrap()
            .len(),
        1,
        "a legacy policy row belongs to the default namespace"
    );
    assert!(
        lookup_policies_for(&engine, txn, "vault", "ledger")
            .unwrap()
            .is_empty(),
        "and must not govern a same-named table in another one"
    );
}

/// A narrow catalog is widened in place, and a row written before the widening still reads.
///
/// The three catalogs gained a schema column. `row::decode` stops at the declared column count and
/// ignores trailing bytes, so a wide row silently decodes narrow — which is what makes the
/// widest-first fallback work, and equally what would let a stale declared shape drop the new
/// column on any decode-and-re-encode. The upgrade closes that by rewriting the rows and declaring
/// the column, so the stored and declared shapes cannot drift apart.
#[test]
fn a_narrow_catalog_is_widened_in_place() {
    use nusadb_btree::BtreeEngine;

    use super::row;

    let engine = BtreeEngine::new();
    let txn = engine.begin(IsolationLevel::default()).unwrap();

    // A pre-upgrade RLS catalog: one column, one row naming a table and no namespace.
    let cat = engine
        .create_table(
            txn,
            &TableDef {
                schema: "public".to_owned(),
                name: "nusadb_rls".to_owned(),
                columns: vec![nusadb_core::engine::ColumnDef {
                    name: "table".to_owned(),
                    ty: ColumnType::Text,
                    nullable: false,
                }],
            },
        )
        .unwrap();
    let bytes = row::encode(
        &[Value::Text("ledger".to_owned())],
        &super::RLS_CATALOG_SCHEMA_LEGACY,
    )
    .unwrap();
    engine.insert(txn, cat, &bytes).unwrap();

    // Writing a marker goes through `ensure`, which upgrades first.
    super::set_table_rls(&engine, txn, "vault", "book", true).unwrap();

    let widened = engine
        .lookup_table_as_of(txn, "nusadb_rls")
        .unwrap()
        .unwrap();
    assert_eq!(
        widened.columns.len(),
        2,
        "the catalog kept its old declared shape while writing rows at the new width"
    );

    // The new row is namespace-exact...
    assert!(super::rls_table_enabled(&engine, txn, "vault", "book").unwrap());
    assert!(!super::rls_table_enabled(&engine, txn, "public", "book").unwrap());
    // ...and the row rewritten by the upgrade still protects what it protected. Both namespaces,
    // because that is the whole property: the upgrade must not answer the question the legacy row
    // left open. Checking only `public` is what let a blanket rewrite convert every legacy marker
    // to `public` and silently unprotect every pre-upgrade table outside it — reachable by
    // enabling row-level security on any unrelated table, which is what triggers the upgrade.
    assert!(super::rls_table_enabled(&engine, txn, "public", "ledger").unwrap());
    assert!(
        super::rls_table_enabled(&engine, txn, "vault", "ledger").unwrap(),
        "the upgrade narrowed a legacy marker to one namespace and unprotected the others"
    );

    // The widened-unknown row is stored as SQL NULL, not as a reserved schema name. `CREATE SCHEMA
    // ""` is accepted, so a name-shaped sentinel was reachable by ordinary DDL: enabling RLS on
    // `"".t` wrote a row indistinguishable from this one and locked out every `t` in the engine.
    let scanned = {
        let cat = engine
            .lookup_table_as_of(txn, "nusadb_rls")
            .unwrap()
            .unwrap();
        let mut rows = Vec::new();
        let mut scan = engine.scan(txn, cat.id).unwrap();
        while let Some((_, bytes)) = scan.try_next().unwrap() {
            rows.push(row::decode(&bytes, &super::RLS_CATALOG_SCHEMA).unwrap());
        }
        rows
    };
    assert!(
        scanned
            .iter()
            .any(|r| matches!(r.as_slice(), [Value::Text(t), Value::Null] if t == "ledger")),
        "the unknown namespace must not be spelled with a value a schema could be named: {scanned:?}"
    );
}

/// A marker that names no namespace refuses to be toggled, and is retired only by dropping the
/// table in the default namespace.
///
/// Split from the widening test above because it asserts a different thing: not that the catalog
/// migrates, but what the statements do once it has. The fixture is the same pre-upgrade shape —
/// a one-column catalog holding a bare marker — reached through `set_table_rls`, which upgrades on
/// the way in.
#[test]
fn an_unrecorded_marker_refuses_a_toggle_but_not_a_drop() {
    use nusadb_btree::BtreeEngine;

    use super::row;

    /// Answers `lookup_table` and `lookup_table_in` so both a bare and a qualified target can be
    /// named. Access questions are answered as a superuser, so nothing here says anything about
    /// authorization, and everything else is the trait default.
    ///
    /// One default is live rather than merely unused: `temp_schema` reads the executor
    /// thread-local shared by every test in this binary, and `lookup_table_ref` probes it before
    /// the search path. Answering `lookup_table_in` is what put it on that path. It stays inert
    /// because a fresh engine has no `nusadb_temp_*` schema, so the probe finds nothing — but the
    /// next person to extend this fixture is the one who would trip it.
    struct OverEngine<'a>(&'a BtreeEngine);
    impl Catalog for OverEngine<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            StorageEngine::lookup_table(self.0, name).map_err(Error::from)
        }
        fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
            StorageEngine::lookup_table_in(self.0, schema, name).map_err(Error::from)
        }
    }

    fn table(schema: &str, name: &str) -> TableDef {
        TableDef {
            schema: schema.to_owned(),
            name: name.to_owned(),
            columns: vec![nusadb_core::engine::ColumnDef {
                name: "id".to_owned(),
                ty: ColumnType::Int,
                nullable: false,
            }],
        }
    }

    let engine = BtreeEngine::new();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    engine
        .create_table(txn, &table("public", "ledger"))
        .unwrap();
    engine.create_schema(txn, "vault").unwrap();
    engine.create_table(txn, &table("vault", "ledger")).unwrap();

    let cat = engine
        .create_table(
            txn,
            &TableDef {
                schema: "public".to_owned(),
                name: "nusadb_rls".to_owned(),
                columns: vec![nusadb_core::engine::ColumnDef {
                    name: "table".to_owned(),
                    ty: ColumnType::Text,
                    nullable: false,
                }],
            },
        )
        .unwrap();
    let bytes = row::encode(
        &[Value::Text("ledger".to_owned())],
        &super::RLS_CATALOG_SCHEMA_LEGACY,
    )
    .unwrap();
    engine.insert(txn, cat, &bytes).unwrap();

    // `ALTER TABLE … {ENABLE|DISABLE} ROW LEVEL SECURITY` refuses: the marker names no namespace,
    // so toggling it for one of them has no answer that is not a silent guess. Driven through the
    // executor rather than the helper, because the refusal is the statement's and that is the
    // distinction the next assertion depends on.
    let toggle = crate::planner::PhysicalPlan::AlterTable(crate::planner::AlterTablePlan::SetRls {
        schema: "vault".to_owned(),
        table: "ledger".to_owned(),
        enabled: false,
    });
    let err = execute_in_txn(toggle, &engine, txn).unwrap_err();
    assert!(
        err.to_string().contains("recorded before namespaces"),
        "disabling must say why it cannot, not report success and change nothing: {err}"
    );

    // First the complement: dropping a same-named table in ANOTHER namespace must leave the
    // marker alone. Retiring it from anywhere would unprotect every namespace it covers — the
    // original defect, reached from the other side, and it would pass every other assertion here.
    let elsewhere = analyze(
        parse("DROP TABLE vault.ledger").unwrap(),
        &OverEngine(&engine),
    )
    .unwrap();
    execute_in_txn(plan(elsewhere), &engine, txn).expect("dropping vault.ledger is permitted");
    assert!(
        super::rls_table_enabled(&engine, txn, "public", "ledger").unwrap(),
        "a drop outside the default namespace retired a marker covering every namespace"
    );

    // `DROP TABLE` must still retire it, and that is asserted as the statement rather than as the
    // cascade's helper. The refusal above belongs to the toggle alone: placed inside
    // `set_table_rls` it caught the drop too, and since the drop is what retires the marker, the
    // state gained no exit — every same-named table undroppable and the marker unremovable. A test
    // for the refusal alone passes in that broken state, so both halves are asserted, each at the
    // layer its statement actually takes.
    let dropped = analyze(parse("DROP TABLE ledger").unwrap(), &OverEngine(&engine)).unwrap();
    execute_in_txn(plan(dropped), &engine, txn)
        .expect("dropping the table in the default namespace must retire an unrecorded marker");
    assert!(
        !super::rls_table_enabled(&engine, txn, "vault", "ledger").unwrap(),
        "and retiring it must release every namespace it covered"
    );
}

/// `CREATE POLICY` and `DROP POLICY` must file and look for a row under the same namespace.
///
/// Both statements resolve their table through the same lookup, so the row is filed and looked for
/// under one namespace. `DROP POLICY` used to name the default namespace as a constant instead —
/// correct only for as long as `CREATE POLICY`'s lookup could reach nothing else, which is a
/// coupling held by a comment rather than by code.
///
/// This test is what showed that: built against a catalog resolving outside `public`, it failed,
/// and the constant went. The same coupling on the trigger side had already drifted for real — the
/// row moved with the table, the drop kept looking in `public`, and the trigger became undroppable
/// while the drop deleted a same-named one belonging to someone else.
///
/// Asserted as *equality between the two plans* rather than equality to any particular namespace,
/// so it keeps holding whatever either side resolves to, and fails the moment they disagree.
#[test]
fn create_and_drop_policy_agree_on_the_namespace() {
    use crate::planner::LogicalPlan;

    /// A catalog whose tables live outside the default namespace.
    ///
    /// Without this the fixture resolves everything to `public`, and the assertion below compares
    /// `"public"` with `"public"` for a reason that has nothing to do with the coupling — it would
    /// keep passing on the very day `CREATE POLICY` starts resolving and the two sides diverge in
    /// production. The whole point is to fail then.
    struct Elsewhere<'a>(&'a MockEngine);

    impl Catalog for Elsewhere<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            Ok(Catalog::lookup_table(self.0, name)?.map(|mut t| {
                t.schema = "app".to_owned();
                t
            }))
        }
        fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
            let _ = schema;
            self.lookup_table(name)
        }
        fn search_path(&self) -> Vec<String> {
            vec!["app".to_owned()]
        }
        fn current_schema(&self) -> String {
            "app".to_owned()
        }
    }

    let engine = MockEngine::new();
    run("CREATE TABLE t (id INT NOT NULL)", &engine).unwrap();
    let catalog = Elsewhere(&engine);

    let created = analyze(
        parse("CREATE POLICY p ON t USING (id > 0)").unwrap(),
        &catalog,
    )
    .unwrap();
    let dropped = analyze(parse("DROP POLICY p ON t").unwrap(), &catalog).unwrap();

    let (LogicalPlan::CreatePolicy(c), LogicalPlan::DropPolicy(d)) = (created, dropped) else {
        panic!("expected a create and a drop policy plan");
    };
    assert_eq!(
        c.schema, d.schema,
        "the two statements file and look for the policy row under different namespaces"
    );
}

// --- Statement atomicity --------------------

#[test]
fn statement_depth_recovers_after_a_panicking_statement() {
    let engine = setup();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        super::run_statement_atomically(&engine, txn, || -> Result<(), Error> {
            panic!("a statement that unwinds")
        })
    }));
    assert!(unwound.is_err());
    // The level taken for the panicking statement is released on unwind, so the next statement
    // on this thread is outermost again and takes its own savepoint.
    assert_eq!(super::statement_depth(), 0);
    assert!(super::run_statement_atomically(&engine, txn, || Ok::<(), Error>(())).is_ok());
    assert_eq!(super::statement_depth(), 0);
}

// --- FOR UPDATE / FOR SHARE: rows that changed after the snapshot -----------------------------

mod lock_rows_changed_since_snapshot {
    use nusadb_core::engine::LockedRow;
    use nusadb_core::{IsolationLevel, StorageEngine, Tid};

    use super::{MockEngine, rows_of, run};
    use crate::ast::Value;
    use crate::error::Error;

    /// `jobs(id, status, note)` with ids 1..=4, all queued.
    fn jobs() -> MockEngine {
        let engine = MockEngine::new();
        run(
            "CREATE TABLE jobs (id INT NOT NULL, status TEXT NOT NULL, note TEXT)",
            &engine,
        )
        .unwrap();
        run(
            "INSERT INTO jobs VALUES (1, 'queued', 'a'), (2, 'queued', 'b'), (3, 'queued', 'c'), (4, 'queued', 'd')",
            &engine,
        )
        .unwrap();
        engine
    }

    fn schema(engine: &MockEngine) -> Vec<nusadb_core::ColumnType> {
        let table = engine.lookup_table("jobs").unwrap().unwrap();
        table.columns.iter().map(|c| c.ty).collect()
    }

    /// The tid of job `id`.
    fn tid(engine: &MockEngine, id: i64) -> Tid {
        let table = engine.lookup_table("jobs").unwrap().unwrap();
        let state = engine.state.lock().unwrap();
        let types = schema_types(&table);
        state.tables_by_id[&table.id]
            .rows
            .iter()
            .find(|(_, tuple)| {
                super::super::row::decode(tuple, &types).unwrap()[0] == Value::Int(id)
            })
            .map(|(tid, _)| *tid)
            .unwrap()
    }

    fn schema_types(table: &nusadb_core::TableSchema) -> Vec<nusadb_core::ColumnType> {
        table.columns.iter().map(|c| c.ty).collect()
    }

    /// Job `id` as another transaction left it.
    fn version(engine: &MockEngine, id: i64, status: &str, note: &str) -> LockedRow {
        let row = vec![
            Value::Int(id),
            Value::Text(status.to_owned()),
            Value::Text(note.to_owned()),
        ];
        LockedRow::Updated(super::super::row::encode(&row, &schema(engine)).unwrap())
    }

    fn script(engine: &MockEngine, id: i64, outcome: Option<LockedRow>) {
        let tid = tid(engine, id);
        engine
            .state
            .lock()
            .unwrap()
            .lock_outcomes
            .insert(tid, outcome);
    }

    fn claim(engine: &MockEngine, sql: &str) -> Result<Vec<Vec<Value>>, Error> {
        run(sql, engine).map(|result| rows_of(result).1)
    }

    const CLAIM: &str = "SELECT id FROM jobs WHERE status = 'queued' ORDER BY id LIMIT 1";

    #[test]
    fn read_committed_skips_a_row_that_no_longer_matches_and_takes_the_next() {
        for lock in ["FOR UPDATE", "FOR UPDATE SKIP LOCKED"] {
            let engine = jobs();
            script(&engine, 1, Some(version(&engine, 1, "done", "a")));
            assert_eq!(
                claim(&engine, &format!("{CLAIM} {lock}")).unwrap(),
                vec![vec![Value::Int(2)]],
                "{lock}"
            );
        }
    }

    #[test]
    fn read_committed_returns_the_newest_version_of_a_row_that_still_matches() {
        let engine = jobs();
        script(&engine, 1, Some(version(&engine, 1, "queued", "changed")));
        let got = claim(
            &engine,
            "SELECT id, note FROM jobs WHERE status = 'queued' ORDER BY id LIMIT 1 FOR UPDATE",
        )
        .unwrap();
        assert_eq!(
            got,
            vec![vec![Value::Int(1), Value::Text("changed".to_owned())]]
        );
    }

    #[test]
    fn read_committed_skips_a_deleted_row() {
        let engine = jobs();
        script(&engine, 1, Some(LockedRow::Deleted));
        script(&engine, 2, Some(LockedRow::Deleted));
        assert_eq!(
            claim(&engine, &format!("{CLAIM} FOR UPDATE")).unwrap(),
            vec![vec![Value::Int(3)]]
        );
    }

    #[test]
    fn a_fixed_snapshot_makes_a_changed_row_a_serialization_conflict() {
        for level in [IsolationLevel::RepeatableRead, IsolationLevel::Serializable] {
            for lock in ["FOR UPDATE", "FOR UPDATE SKIP LOCKED", "FOR SHARE"] {
                for outcome in [Some(LockedRow::Deleted), None] {
                    let engine = jobs();
                    engine.state.lock().unwrap().isolation = Some(level);
                    let outcome = outcome.unwrap_or_else(|| version(&engine, 1, "done", "a"));
                    script(&engine, 1, Some(outcome));
                    let err = claim(&engine, &format!("{CLAIM} {lock}")).unwrap_err();
                    assert!(
                        matches!(
                            err,
                            Error::Core(nusadb_core::Error::SerializationConflict { .. })
                        ),
                        "{level:?} {lock}: {err:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_row_locked_elsewhere_is_skipped_or_a_conflict_as_before() {
        let engine = jobs();
        script(&engine, 1, None);
        assert_eq!(
            claim(&engine, &format!("{CLAIM} FOR UPDATE SKIP LOCKED")).unwrap(),
            vec![vec![Value::Int(2)]]
        );
        assert!(matches!(
            claim(&engine, &format!("{CLAIM} FOR UPDATE")),
            Err(Error::Core(
                nusadb_core::Error::SerializationConflict { .. }
            ))
        ));
    }

    #[test]
    fn a_changed_row_that_now_sorts_later_is_still_the_row_returned() {
        // Job 1 is the first by `note` in the snapshot, so it is the one locked; its newest version
        // sorts last. The pipeline must still return job 1 (the row it locked, at its new values),
        // never job 2, which nobody locked.
        let engine = jobs();
        script(&engine, 1, Some(version(&engine, 1, "queued", "z")));
        let got = claim(
            &engine,
            "SELECT id, note FROM jobs WHERE status = 'queued' ORDER BY note LIMIT 1 FOR UPDATE",
        )
        .unwrap();
        assert_eq!(got, vec![vec![Value::Int(1), Value::Text("z".to_owned())]]);
    }

    #[test]
    fn the_output_is_exactly_the_rows_locked() {
        // Every row ties on the sort key, so the pipeline's own sort may order them differently
        // from the lock step; the rows past the cap are hidden, so the limit still returns the
        // row that was locked.
        let engine = jobs();
        script(&engine, 1, Some(version(&engine, 1, "done", "a")));
        let got = claim(
            &engine,
            "SELECT id FROM jobs ORDER BY status LIMIT 2 FOR UPDATE",
        )
        .unwrap();
        let ids: Vec<Value> = got.into_iter().map(|r| r[0].clone()).collect();
        assert_eq!(ids.len(), 2);
        // Row 1 changed but still matches (no WHERE), so it is locked and read as its new version.
        assert!(
            ids.contains(&Value::Int(1)) && ids.contains(&Value::Int(2)),
            "{ids:?}"
        );
    }
}

/// `UPDATE`/`DELETE` find their target through a partial unique index whose predicate the `WHERE`
/// implies (a point lookup), and fall back to a scan when it does not.
#[test]
fn dml_point_lookup_uses_an_implied_partial_unique_index() {
    use nusadb_btree::BtreeEngine;

    struct Cat<'a>(&'a BtreeEngine);
    impl Catalog for Cat<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            self.0.lookup_table(name).map_err(Into::into)
        }
    }

    let engine = BtreeEngine::new();
    let mut session = crate::Session::new(&engine);
    for sql in [
        "CREATE TABLE u (id INT NOT NULL, email TEXT, state TEXT)",
        "INSERT INTO u SELECT g, CASE WHEN g % 3 = 0 THEN NULL ELSE 'e' || g END, \
         CASE WHEN g % 2 = 0 THEN 'live' ELSE 'gone' END FROM generate_series(1, 50) g",
        "CREATE UNIQUE INDEX u_email ON u (email) WHERE email IS NOT NULL",
        "CREATE UNIQUE INDEX u_live ON u (id) WHERE state = 'live'",
    ] {
        session
            .execute(plan(analyze(parse(sql).unwrap(), &Cat(&engine)).unwrap()))
            .unwrap();
    }
    let found = |sql: &str| {
        let crate::planner::LogicalPlan::Delete(delete) =
            analyze(parse(sql).unwrap(), &Cat(&engine)).unwrap()
        else {
            panic!("not a DELETE: {sql}");
        };
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        let out =
            super::dml::try_point_get_rows(&delete.table, delete.filter.as_ref(), &engine, txn)
                .unwrap()
                .map(|rows| {
                    rows.into_iter()
                        .map(|(_, row)| row[0].clone())
                        .collect::<Vec<_>>()
                });
        engine.commit(txn).unwrap();
        out
    };
    // `email = 'e5'` implies `email IS NOT NULL`: a point lookup through `u_email`.
    assert_eq!(
        found("DELETE FROM u WHERE email = 'e5'"),
        Some(vec![Value::Int(5)])
    );
    // `state = 'live'` beside `id = 8` implies `u_live`'s predicate.
    assert_eq!(
        found("DELETE FROM u WHERE id = 8 AND state = 'live'"),
        Some(vec![Value::Int(8)])
    );
    // Without the predicate the partial index could miss the row: a scan.
    assert_eq!(found("DELETE FROM u WHERE id = 8"), None);
    assert_eq!(found("DELETE FROM u WHERE email IS NULL"), None);
}

/// `REINDEX INDEX` and `REINDEX TABLE` bring a partial index back to exactly the rows its predicate
/// accepts: an entry for a row it should not hold is dead-stamped, and a row it should hold gets
/// its entry back. The index is damaged here by writing entries behind the SQL layer's back.
#[test]
fn reindex_repairs_partial_index_membership() {
    use nusadb_btree::BtreeEngine;

    struct Cat<'a>(&'a BtreeEngine);
    impl Catalog for Cat<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            self.0.lookup_table(name).map_err(Into::into)
        }
        fn list_indexes(&self, table: &str) -> Result<Vec<crate::IndexInfo>, Error> {
            let txn = self.0.begin(IsolationLevel::default())?;
            let out = super::catalog_list_indexes(self.0, txn, table);
            self.0.commit(txn)?;
            out
        }
    }

    let engine = BtreeEngine::new();
    let mut session = crate::Session::new(&engine);
    let mut exec = |sql: &str| {
        session
            .execute(plan(analyze(parse(sql).unwrap(), &Cat(&engine)).unwrap()))
            .unwrap()
    };
    exec("CREATE TABLE r (id INT NOT NULL, v INT, k INT NOT NULL)");
    exec("INSERT INTO r VALUES (1, 10, 1), (2, 1, 2), (3, NULL, 3), (4, 20, 4)");
    exec("CREATE INDEX r_i ON r (k) WHERE v > 5");

    let ids = |result: ExecutionResult| -> Vec<Value> {
        let (_, rows) = rows_of(result);
        let mut out: Vec<Value> = rows.into_iter().map(|r| r[0].clone()).collect();
        out.sort_by_key(|v| match v {
            Value::Int(i) => *i,
            _ => i64::MAX,
        });
        out
    };
    let damage = || {
        let table = engine.lookup_table("r").unwrap().unwrap();
        let index = engine.lookup_index("r_i").unwrap().unwrap();
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        let mut scan = engine.scan(txn, table.id).unwrap();
        let mut tids = HashMap::new();
        while let Some((tid, tuple)) = scan.try_next().unwrap() {
            let row = super::row::decode(&tuple, &super::column_types(&table)).unwrap();
            if let Value::Int(id) = row[0] {
                tids.insert(id, tid);
            }
        }
        drop(scan);
        let key = |k: i64| super::index_key::encode_index_key(&[Value::Int(k)]).unwrap();
        // Row 2 (v = 1) gets an entry it should not have, under a key ahead of every other.
        engine.index_insert(txn, index, &key(0), tids[&2]).unwrap();
        // Row 4 (v = 20) loses the entry it should have.
        engine.index_delete(txn, index, &key(4), tids[&4]).unwrap();
        engine.commit(txn).unwrap();
    };

    let top = "SELECT id FROM r WHERE v > 5 ORDER BY k LIMIT 1";
    let all = "SELECT id FROM r WHERE v > 5 AND k >= 0";
    for reindex in ["REINDEX INDEX r_i", "REINDEX TABLE r"] {
        damage();
        // The damage shows: the capped ordered read meets row 2 first, and row 4 is missing.
        assert_eq!(ids(exec(top)), Vec::<Value>::new(), "{reindex}");
        assert_eq!(ids(exec(all)), vec![Value::Int(1)], "{reindex}");
        // A REPEATABLE READ transaction open across the REINDEX keeps reading what it read: the
        // entry the REINDEX takes out is dead-stamped, not removed.
        let mut reader = crate::Session::new(&engine);
        let mut read = |sql: &str| {
            reader
                .execute(plan(analyze(parse(sql).unwrap(), &Cat(&engine)).unwrap()))
                .unwrap()
        };
        read("BEGIN ISOLATION LEVEL REPEATABLE READ");
        assert_eq!(ids(read(top)), Vec::<Value>::new(), "{reindex}");
        exec(reindex);
        assert_eq!(ids(exec(top)), vec![Value::Int(1)], "{reindex}");
        assert_eq!(
            ids(exec(all)),
            vec![Value::Int(1), Value::Int(4)],
            "{reindex}"
        );
        assert_eq!(ids(read(top)), Vec::<Value>::new(), "{reindex}");
        read("COMMIT");
        assert_eq!(ids(read(top)), vec![Value::Int(1)], "{reindex}");
    }
}

// --- Catalog reads of a privilege check -----

/// The scans of the column-grant catalog while `sql` is analyzed as `user`, under one catalog as a
/// connection builds one per statement.
fn column_grant_reads(engine: &MockEngine, user: &str, sql: &str) -> u32 {
    catalog_reads(engine, crate::rbac::COLUMN_PRIVILEGE_CATALOG, user, sql)
}

/// The scans of `catalog_table` while `sql` is analyzed as `user`, under one catalog as a
/// connection builds one per statement.
fn catalog_reads(engine: &MockEngine, catalog_table: &str, user: &str, sql: &str) -> u32 {
    let before = engine.scans_of(catalog_table);
    let catalog = super::SessionCatalog::new(
        engine,
        TxnId(1),
        user,
        crate::search_path_schemas(None),
        &HashMap::new(),
    );
    analyze(parse(sql).unwrap(), &catalog).unwrap();
    engine.scans_of(catalog_table) - before
}

/// A table of 50 columns, a parent of 20 partitions and two roles over them: `writer` holds table
/// privileges and `restricted` column grants that leave most columns out.
fn grants_fixture() -> MockEngine {
    let engine = MockEngine::new();
    let columns: Vec<String> = (1..50).map(|i| format!("c{i} INT")).collect();
    let mut setup = vec![
        format!("CREATE TABLE wide (id INT, {})", columns.join(", ")),
        "CREATE ROLE writer".to_owned(),
        "CREATE ROLE restricted".to_owned(),
        "GRANT INSERT, UPDATE, DELETE ON wide TO writer".to_owned(),
        "GRANT DELETE ON wide TO restricted".to_owned(),
        "GRANT SELECT (id, c1, c2, c3), UPDATE (c1) ON wide TO restricted".to_owned(),
        "CREATE TABLE parts (id INT, v INT, w TEXT) PARTITION BY RANGE (id)".to_owned(),
        "GRANT SELECT (id, v), UPDATE (v) ON parts TO restricted".to_owned(),
        "GRANT DELETE ON parts TO restricted".to_owned(),
    ];
    for i in 0..20 {
        setup.push(format!(
            "CREATE TABLE parts_{i} PARTITION OF parts FOR VALUES FROM ({}) TO ({})",
            i * 10,
            (i + 1) * 10
        ));
    }
    for sql in setup {
        run(&sql, &engine).unwrap();
    }
    engine
}

/// Whatever the number of columns, tables and privileges a statement checks, the column grants are
/// read once, on one table as under the partitions of a parent.
#[test]
fn a_statement_reads_the_column_grants_once() {
    let engine = grants_fixture();
    let reads = [
        "DELETE FROM wide WHERE id = 1",
        "UPDATE wide SET c1 = c2 + c3 WHERE id = 1",
        "DELETE FROM parts WHERE id = 1",
        "UPDATE parts SET v = v + 1 WHERE id >= 0",
    ]
    .map(|sql| column_grant_reads(&engine, "restricted", sql));
    assert_eq!(reads, [1, 1, 1, 1]);
}

/// A statement asks about several privileges on its target, and about SELECT more than once when an
/// arbiter and the rest of an upsert read the target. The answers all come from one read of the
/// owners and the table grants, which a table-wide role would otherwise pay for per question.
#[test]
fn a_statement_reads_the_owners_and_the_table_grants_once() {
    use crate::rbac::{OWNER_CATALOG, PRIVILEGE_CATALOG};

    let engine = grants_fixture();
    run("GRANT SELECT ON wide TO writer", &engine).unwrap();
    for sql in [
        "INSERT INTO wide (id) VALUES (1) ON CONFLICT (id) DO NOTHING",
        "INSERT INTO wide (id) VALUES (1) ON CONFLICT (id) DO NOTHING RETURNING *",
        "INSERT INTO wide (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET c1 = excluded.c1",
        "UPDATE wide SET c1 = c2 WHERE id = 1 RETURNING *",
    ] {
        assert_eq!(
            catalog_reads(&engine, PRIVILEGE_CATALOG, "writer", sql),
            1,
            "{sql}"
        );
        assert_eq!(
            catalog_reads(&engine, OWNER_CATALOG, "writer", sql),
            1,
            "{sql}"
        );
    }
}

/// A statement that reads no column of its target asks nothing about SELECT, so it costs what it
/// cost before columns of the target were checked.
#[test]
fn a_statement_that_reads_nothing_of_its_target_reads_no_select_grants() {
    let engine = grants_fixture();
    let reads = [
        "DELETE FROM wide",
        "UPDATE wide SET c1 = 1",
        "UPDATE wide SET c1 = DEFAULT",
        "INSERT INTO wide (id) VALUES (1)",
    ]
    .map(|sql| column_grant_reads(&engine, "writer", sql));
    assert_eq!(reads, [0, 0, 0, 0]);
}

/// One resolved session reads the grants of a table once, whatever it is asked and however often it
/// is cloned, and decides each column as a fresh read would; another transaction reads them again.
#[test]
fn a_resolved_session_decides_every_column_from_one_read() {
    use crate::ast::Privilege;
    use crate::rbac::{COLUMN_PRIVILEGE_CATALOG, ResolvedSession, has_column_privilege};

    let engine = grants_fixture();
    let txn = TxnId(1);
    let session = ResolvedSession::resolve(&engine, txn, "restricted").unwrap();
    let before = engine.scans_of(COLUMN_PRIVILEGE_CATALOG);
    let mut read = Vec::new();
    for i in 1..50 {
        let column = format!("c{i}");
        read.push(
            session
                .clone()
                .has_column_privilege(&engine, txn, "public.wide", &column, Privilege::Select)
                .unwrap(),
        );
    }
    assert_eq!(engine.scans_of(COLUMN_PRIVILEGE_CATALOG) - before, 1);
    assert_eq!(read.iter().filter(|&&granted| granted).count(), 3);
    for (i, granted) in read.into_iter().enumerate() {
        let column = format!("c{}", i + 1);
        let fresh = has_column_privilege(
            &engine,
            txn,
            "restricted",
            "public.wide",
            &column,
            Privilege::Select,
        )
        .unwrap();
        assert_eq!(granted, fresh, "{column}");
    }

    let before = engine.scans_of(COLUMN_PRIVILEGE_CATALOG);
    session
        .has_column_privilege(&engine, TxnId(2), "public.wide", "c1", Privilege::Select)
        .unwrap();
    assert_eq!(engine.scans_of(COLUMN_PRIVILEGE_CATALOG) - before, 1);
}

/// A revoke on many tables reads the privilege catalog a fixed number of times, however many tables
/// it names, and takes every grant it names.
#[test]
fn a_revoke_on_many_tables_reads_the_privilege_catalog_once() {
    use crate::rbac::PRIVILEGE_CATALOG;

    let engine = MockEngine::new();
    run("CREATE ROLE reader", &engine).unwrap();
    let tables: Vec<String> = (0..40).map(|i| format!("r{i}")).collect();
    for table in &tables {
        run(&format!("CREATE TABLE {table} (a INT)"), &engine).unwrap();
    }
    let list = tables.join(", ");
    run(
        &format!("GRANT SELECT, INSERT ON {list} TO reader WITH GRANT OPTION"),
        &engine,
    )
    .unwrap();
    assert_eq!(
        crate::rbac::all_grants(&engine, TxnId(1)).unwrap().len(),
        80
    );
    let before = engine.scans_of(PRIVILEGE_CATALOG);
    run(
        &format!("REVOKE GRANT OPTION FOR INSERT ON {list} FROM reader"),
        &engine,
    )
    .unwrap();
    run(&format!("REVOKE SELECT ON {list} FROM reader"), &engine).unwrap();
    assert!(engine.scans_of(PRIVILEGE_CATALOG) - before <= 2);
    let grants = crate::rbac::all_grants(&engine, TxnId(1)).unwrap();
    assert_eq!(grants.len(), 40);
    assert!(
        grants
            .iter()
            .all(|g| g.privilege == crate::ast::Privilege::Insert && !g.grantable)
    );
}

/// Run `sql` as `user`, in a session of its own as a connection would.
fn run_as(user: &str, sql: &str, engine: &MockEngine) -> Result<ExecutionResult, Error> {
    let mut session = super::Session::new(engine);
    session.set_current_user(user);
    session.execute(plan(analyze(parse(sql)?, engine)?))
}

/// A revoke on many tables reads the owner catalog a fixed number of times, however many tables
/// it names and whoever runs it, and still reaches the grants an earlier release recorded under
/// the member who made them through the role's option.
#[test]
fn a_revoke_on_many_tables_reads_the_owners_a_fixed_number_of_times() {
    use crate::ast::{Grantee, ObjectKind, Privilege};
    use crate::rbac::{GrantRecord, OWNER_CATALOG, PRIVILEGE_CATALOG};

    let engine = MockEngine::new();
    for sql in [
        "CREATE ROLE team",
        "CREATE ROLE erin",
        "CREATE ROLE dave",
        "CREATE ROLE reader",
        "GRANT team TO erin",
    ] {
        run(sql, &engine).unwrap();
    }
    let tables: Vec<String> = (0..40).map(|i| format!("o{i}")).collect();
    for table in &tables {
        run(&format!("CREATE TABLE {table} (a INT)"), &engine).unwrap();
    }
    let list = tables.join(", ");
    run(
        &format!("GRANT SELECT, INSERT ON {list} TO team WITH GRANT OPTION"),
        &engine,
    )
    .unwrap();
    let reads = |user: &str, sql: &str| {
        let owners = engine.scans_of(OWNER_CATALOG);
        let grants = engine.scans_of(PRIVILEGE_CATALOG);
        run_as(user, sql, &engine).unwrap();
        (
            engine.scans_of(OWNER_CATALOG) - owners,
            engine.scans_of(PRIVILEGE_CATALOG) - grants,
        )
    };

    // A superuser's revoke, with nothing recorded under a member: no owner is needed.
    run(&format!("GRANT INSERT ON {list} TO reader"), &engine).unwrap();
    let (owners, _) = reads(
        crate::BOOTSTRAP_SUPERUSER,
        &format!("REVOKE INSERT ON {list} FROM reader"),
    );
    assert_eq!(owners, 0);

    // A member revoking what it granted through its role's option.
    run_as(
        "erin",
        &format!("GRANT INSERT ON {list} TO reader"),
        &engine,
    )
    .unwrap();
    let (owners, grants) = reads("erin", &format!("REVOKE INSERT ON {list} FROM reader"));
    assert!(owners <= 1, "{owners} reads of the owners");
    assert!(grants <= 2, "{grants} reads of the grants");

    // Grants an earlier release recorded under erin, who made them through team's option.
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    for table in &tables {
        crate::rbac::insert_grant(
            &engine,
            txn,
            &GrantRecord {
                grantee: Grantee::Role("dave".to_owned()),
                kind: ObjectKind::Table,
                object: format!("public.{table}"),
                privilege: Privilege::Select,
                grantor: "erin".to_owned(),
                grantable: false,
            },
        )
        .unwrap();
    }
    engine.commit(txn).unwrap();
    let (owners, _) = reads(
        crate::BOOTSTRAP_SUPERUSER,
        &format!("REVOKE SELECT ON {list} FROM team CASCADE"),
    );
    assert!(owners <= 1, "{owners} reads of the owners");
    let left = crate::rbac::all_grants(&engine, TxnId(1)).unwrap();
    assert!(
        left.iter().all(|g| g.privilege == Privilege::Insert),
        "{left:?}"
    );
}

/// The owners of several objects read in one pass are those read one at a time: an object with no
/// owner row, and one with two rows that disagree, read as the bootstrap superuser's.
#[test]
fn owners_read_in_one_pass_match_those_read_one_at_a_time() {
    use crate::ast::ObjectKind;
    use crate::rbac::{OWNER_CATALOG, latest_owners, object_owner, set_owner};

    let engine = MockEngine::new();
    for sql in [
        "CREATE TABLE a1 (a INT)",
        "CREATE TABLE a2 (a INT)",
        "CREATE TABLE a3 (a INT)",
    ] {
        run(sql, &engine).unwrap();
    }
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    set_owner(&engine, txn, ObjectKind::Table, "public.a1", "erin").unwrap();
    set_owner(&engine, txn, ObjectKind::Table, "public.a2", "erin").unwrap();
    // A second row naming another owner, as an earlier build could leave.
    let catalog = engine
        .lookup_table_as_of(txn, OWNER_CATALOG)
        .unwrap()
        .unwrap();
    let second = super::row::encode(
        &[
            Value::Text(ObjectKind::Table.as_str().to_owned()),
            Value::Text("public.a2".to_owned()),
            Value::Text("dave".to_owned()),
        ],
        &[ColumnType::Text, ColumnType::Text, ColumnType::Text],
    )
    .unwrap();
    engine.insert(txn, catalog.id, &second).unwrap();
    crate::rbac::clear_owner(&engine, txn, ObjectKind::Table, "public.a3").unwrap();
    engine.commit(txn).unwrap();

    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let objects: Vec<(ObjectKind, String)> = ["public.a1", "public.a2", "public.a3"]
        .into_iter()
        .map(|o| (ObjectKind::Table, o.to_owned()))
        .collect();
    let read = latest_owners(&engine, txn, &objects).unwrap();
    let expected = [
        "erin",
        crate::BOOTSTRAP_SUPERUSER,
        crate::BOOTSTRAP_SUPERUSER,
    ];
    for ((kind, object), owner) in objects.iter().zip(expected) {
        assert_eq!(read[&(*kind, object.clone())], owner, "{object}");
        assert_eq!(
            object_owner(&engine, txn, *kind, object).unwrap(),
            owner,
            "{object}"
        );
    }
}

/// The access book read for a whole statement answers as the session does object by object: an
/// owner row naming the role owns, two rows that disagree read as the bootstrap superuser's in
/// either order, a grant to `PUBLIC` holds, and a built-in `PUBLIC` grant holds until revoked.
#[test]
fn the_access_book_answers_as_the_session_does() {
    use crate::ast::{ObjectKind, Privilege};
    use crate::rbac::{AccessBook, OWNER_CATALOG, ResolvedSession, set_owner};

    let engine = MockEngine::new();
    for sql in [
        "CREATE ROLE erin",
        "CREATE ROLE dave",
        "CREATE TABLE a1 (a INT)",
        "CREATE TABLE a2 (a INT)",
        "CREATE TABLE a3 (a INT)",
        "CREATE TABLE a4 (a INT)",
        "GRANT SELECT ON a4 TO PUBLIC",
    ] {
        run(sql, &engine).unwrap();
    }
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    set_owner(&engine, txn, ObjectKind::Table, "public.a1", "erin").unwrap();
    set_owner(&engine, txn, ObjectKind::Table, "public.a2", "erin").unwrap();
    set_owner(&engine, txn, ObjectKind::Table, "public.a3", "dave").unwrap();
    crate::rbac::set_builtin_grant_revoked(
        &engine,
        txn,
        ObjectKind::Function,
        "fb",
        Privilege::Execute,
        true,
    )
    .unwrap();
    let catalog = engine
        .lookup_table_as_of(txn, OWNER_CATALOG)
        .unwrap()
        .unwrap();
    // A second row naming another owner for `a2` (after erin's) and for `a3` (before erin's).
    for (object, owner) in [("public.a2", "dave"), ("public.a3", "erin")] {
        let row = super::row::encode(
            &[
                Value::Text(ObjectKind::Table.as_str().to_owned()),
                Value::Text(object.to_owned()),
                Value::Text(owner.to_owned()),
            ],
            &[ColumnType::Text, ColumnType::Text, ColumnType::Text],
        )
        .unwrap();
        engine.insert(txn, catalog.id, &row).unwrap();
    }
    engine.commit(txn).unwrap();

    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let book = AccessBook::load(&engine, txn, "erin").unwrap();
    let session = ResolvedSession::resolve(&engine, txn, "erin").unwrap();
    for (kind, object, privilege, expected) in [
        (ObjectKind::Table, "public.a1", Privilege::Delete, true),
        (ObjectKind::Table, "public.a2", Privilege::Select, false),
        (ObjectKind::Table, "public.a3", Privilege::Select, false),
        (ObjectKind::Table, "public.a4", Privilege::Select, true),
        (ObjectKind::Table, "public.a4", Privilege::Insert, false),
        (ObjectKind::Function, "fa", Privilege::Execute, true),
        (ObjectKind::Function, "fb", Privilege::Execute, false),
    ] {
        assert_eq!(
            book.holds_any(kind, object, &[privilege]),
            expected,
            "{object} {privilege:?}"
        );
        assert_eq!(
            session
                .has_privilege(&engine, txn, kind, object, privilege)
                .unwrap(),
            expected,
            "{object} {privilege:?}"
        );
    }
    assert!(book.owns(ObjectKind::Table, "public.a1"));
    assert!(!book.owns(ObjectKind::Table, "public.a2"));
    assert!(!book.owns(ObjectKind::Table, "public.a3"));
    assert!(
        AccessBook::load(&engine, txn, crate::BOOTSTRAP_SUPERUSER)
            .unwrap()
            .owns(ObjectKind::Table, "public.a2")
    );
}

/// A member of the bootstrap superuser is not a superuser: it holds the bootstrap superuser's rights
/// as an owner, over the objects owner rows give to it and the objects with no owner row (or two
/// rows that disagree), and none over an object whose owner row names another role. The book
/// answers as the session does object by object, whichever hash it reads owner rows with.
#[test]
fn a_member_of_the_bootstrap_superuser_owns_what_it_owns_and_no_other_roles_objects() {
    use crate::ast::{ObjectKind, Privilege};
    use crate::rbac::{AccessBook, OWNER_CATALOG, ResolvedSession, clear_owner, set_owner};

    let engine = MockEngine::new();
    for sql in [
        "CREATE ROLE erin",
        "CREATE ROLE mem",
        "GRANT \"nusadb-root\" TO mem",
        "CREATE TABLE theirs (a INT)",
        "CREATE TABLE roots (a INT)",
        "CREATE TABLE unowned (a INT)",
        "CREATE TABLE torn (a INT)",
    ] {
        run(sql, &engine).unwrap();
    }
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    set_owner(&engine, txn, ObjectKind::Table, "public.theirs", "erin").unwrap();
    set_owner(
        &engine,
        txn,
        ObjectKind::Table,
        "public.roots",
        crate::BOOTSTRAP_SUPERUSER,
    )
    .unwrap();
    clear_owner(&engine, txn, ObjectKind::Table, "public.unowned").unwrap();
    set_owner(&engine, txn, ObjectKind::Table, "public.torn", "erin").unwrap();
    let catalog = engine
        .lookup_table_as_of(txn, OWNER_CATALOG)
        .unwrap()
        .unwrap();
    engine
        .insert(
            txn,
            catalog.id,
            &text_row(&[ObjectKind::Table.as_str(), "public.torn", "mem"]),
        )
        .unwrap();
    engine.commit(txn).unwrap();

    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let session = ResolvedSession::resolve(&engine, txn, "mem").unwrap();
    assert!(!session.is_superuser());
    for book in [
        AccessBook::load(&engine, txn, "mem").unwrap(),
        AccessBook::load_colliding(&engine, txn, "mem").unwrap(),
    ] {
        assert!(!book.is_superuser());
        for (object, owned) in [
            ("public.theirs", false),
            ("public.roots", true),
            ("public.unowned", true),
            ("public.torn", true),
        ] {
            assert_eq!(book.owns(ObjectKind::Table, object), owned, "{object}");
            assert_eq!(
                session
                    .owns_object(&engine, txn, ObjectKind::Table, object)
                    .unwrap(),
                owned,
                "{object}"
            );
            assert_eq!(
                book.holds_any(ObjectKind::Table, object, &[Privilege::Select]),
                owned,
                "{object}"
            );
            assert_eq!(
                session
                    .has_privilege(&engine, txn, ObjectKind::Table, object, Privilege::Select)
                    .unwrap(),
                owned,
                "{object}"
            );
            assert_eq!(
                book.definitions(&engine, txn)
                    .owns(ObjectKind::Table, object)
                    .unwrap(),
                owned,
                "{object}"
            );
        }
    }
}

/// The role the stored-name fixture's checks are made for.
const STORED_NAME_USER: &str = "bj\u{f8}rn";

/// What [`STORED_NAME_USER`] may do to each table of [`stored_names_fixture`]: (table, owns, holds
/// `SELECT`, holds `INSERT`).
const STORED_NAME_TABLES: [(&str, bool, bool, bool); 8] = [
    ("public.t1", true, true, true),
    ("public.t2", false, false, false),
    ("public.t3", false, false, false),
    ("public.t4", true, true, true),
    ("public.t5", false, false, false),
    ("public.t6", false, false, false),
    ("public.t7", false, false, false),
    ("public.t8", false, false, false),
];

/// What [`STORED_NAME_USER`] may do to the columns of `t8`: (column, privilege, held).
const STORED_NAME_COLUMNS: [(&str, crate::ast::Privilege, bool); 3] = [
    ("a", crate::ast::Privilege::Select, false),
    ("b", crate::ast::Privilege::Update, true),
    ("b", crate::ast::Privilege::Select, false),
];

/// Encode a row of text values.
fn text_row(values: &[&str]) -> Vec<u8> {
    let row: Vec<Value> = values
        .iter()
        .map(|v| Value::Text((*v).to_owned()))
        .collect();
    super::row::encode(&row, &vec![ColumnType::Text; row.len()]).unwrap()
}

/// Roles and grants whose names a byte comparison could confuse: a quoted name with a dot and a
/// space, names with a multibyte character, a name that is a prefix of another and one another is
/// a prefix of; `bjørn` is a member of `a.b c`. Two tables have two owner rows that disagree, the
/// session's first or second, and one owner row of another kind shares a table's name.
fn stored_names_fixture() -> MockEngine {
    use crate::ast::ObjectKind;
    use crate::rbac::{OWNER_CATALOG, set_owner};

    let engine = MockEngine::new();
    for sql in [
        "CREATE ROLE \"bj\u{f8}rn\"",
        "CREATE ROLE \"bj\u{f8}\"",
        "CREATE ROLE \"bj\u{f8}rnx\"",
        "CREATE ROLE \"a.b c\"",
        "GRANT \"a.b c\" TO \"bj\u{f8}rn\"",
        "CREATE TABLE t1 (a INT)",
        "CREATE TABLE t2 (a INT)",
        "CREATE TABLE t3 (a INT)",
        "CREATE TABLE t4 (a INT)",
        "CREATE TABLE t5 (a INT)",
        "CREATE TABLE t6 (a INT)",
        "CREATE TABLE t7 (a INT)",
        "CREATE TABLE t8 (a INT, b INT)",
        "GRANT SELECT ON t2 TO \"bj\u{f8}\"",
        "GRANT SELECT ON t3 TO \"bj\u{f8}rnx\"",
        "GRANT INSERT ON t4 TO \"a.b c\"",
        "GRANT SELECT (a) ON t8 TO \"bj\u{f8}\"",
        "GRANT UPDATE (b) ON t8 TO \"bj\u{f8}rn\"",
    ] {
        run(sql, &engine).unwrap();
    }
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    for (kind, object, owner) in [
        (ObjectKind::Table, "public.t1", "bj\u{f8}rn"),
        (ObjectKind::Table, "public.t2", "bj\u{f8}"),
        (ObjectKind::Table, "public.t3", "bj\u{f8}rnx"),
        (ObjectKind::Table, "public.t4", "a.b c"),
        (ObjectKind::Table, "public.t5", "bj\u{f8}rn"),
        (ObjectKind::Table, "public.t6", "bj\u{f8}rnx"),
        (ObjectKind::Table, "public.t8", "dave"),
        (ObjectKind::Schema, "public.t2", "bj\u{f8}rn"),
    ] {
        set_owner(&engine, txn, kind, object, owner).unwrap();
    }
    let owners = engine
        .lookup_table_as_of(txn, OWNER_CATALOG)
        .unwrap()
        .unwrap();
    for (object, owner) in [("public.t5", "bj\u{f8}"), ("public.t6", "bj\u{f8}rn")] {
        let row = text_row(&[ObjectKind::Table.as_str(), object, owner]);
        engine.insert(txn, owners.id, &row).unwrap();
    }
    engine.commit(txn).unwrap();
    engine
}

/// The access books of [`STORED_NAME_USER`], read under the hash the server uses and under one
/// every owner row shares, answer as [`STORED_NAME_TABLES`] and [`STORED_NAME_COLUMNS`] say.
fn assert_stored_name_books(engine: &MockEngine, txn: TxnId) {
    use crate::ast::{ObjectKind, Privilege};
    use crate::rbac::AccessBook;

    for book in [
        AccessBook::load(engine, txn, STORED_NAME_USER).unwrap(),
        AccessBook::load_colliding(engine, txn, STORED_NAME_USER).unwrap(),
    ] {
        for (object, owns, select, insert) in STORED_NAME_TABLES {
            assert_eq!(book.owns(ObjectKind::Table, object), owns, "{object}");
            for (privilege, held) in [(Privilege::Select, select), (Privilege::Insert, insert)] {
                assert_eq!(
                    book.holds_any(ObjectKind::Table, object, &[privilege]),
                    held,
                    "{object} {privilege:?}"
                );
            }
        }
        assert!(book.owns(ObjectKind::Schema, "public.t2"));
        for (column, privilege, held) in STORED_NAME_COLUMNS {
            assert_eq!(
                book.holds_on_column("public.t8", column, &[privilege]),
                held,
                "{column} {privilege:?}"
            );
        }
        assert!(!book.holds_on_any_column("public.t7", &[Privilege::Select]));
    }
}

/// The access book matches owners and grantees by the bytes their names are stored as and gives
/// the session's answers for names a byte comparison could confuse. An owner row naming another
/// role is kept only as a hash, so two rows that disagree are found whatever their order, also
/// when every hash collides (each object the session owns is then read again, which changes no
/// answer), and an owner row of another kind does not count.
#[test]
fn the_access_book_matches_names_as_stored_and_a_hash_collision_changes_no_answer() {
    use crate::ast::{ObjectKind, Privilege};
    use crate::rbac::ResolvedSession;

    let engine = stored_names_fixture();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    assert_stored_name_books(&engine, txn);
    let session = ResolvedSession::resolve(&engine, txn, STORED_NAME_USER).unwrap();
    for (object, owns, select, insert) in STORED_NAME_TABLES {
        assert_eq!(
            session
                .owns_object(&engine, txn, ObjectKind::Table, object)
                .unwrap(),
            owns,
            "{object}"
        );
        for (privilege, held) in [(Privilege::Select, select), (Privilege::Insert, insert)] {
            assert_eq!(
                session
                    .has_privilege(&engine, txn, ObjectKind::Table, object, privilege)
                    .unwrap(),
                held,
                "{object} {privilege:?}"
            );
        }
    }
    assert!(
        session
            .owns_object(&engine, txn, ObjectKind::Schema, "public.t2")
            .unwrap()
    );
    for (column, privilege, held) in STORED_NAME_COLUMNS {
        assert_eq!(
            session
                .has_column_privilege(&engine, txn, "public.t8", column, privilege)
                .unwrap(),
            held,
            "{column} {privilege:?}"
        );
    }
}

/// Owners read in one pass are matched by kind and by the whole stored name, and match those read
/// one at a time, for names with a multibyte character and names that are prefixes of others.
#[test]
fn owners_read_in_one_pass_are_matched_by_kind_and_whole_name() {
    use crate::ast::ObjectKind;
    use crate::rbac::{latest_owners, object_owner};

    let engine = stored_names_fixture();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let objects: Vec<(ObjectKind, String)> = [
        (ObjectKind::Table, "public.t1"),
        (ObjectKind::Table, "public.t2"),
        (ObjectKind::Schema, "public.t2"),
        (ObjectKind::Table, "public.t5"),
        (ObjectKind::Table, "public.t6"),
        (ObjectKind::Table, "public.t"),
        (ObjectKind::Table, "public.t2"),
    ]
    .into_iter()
    .map(|(kind, object)| (kind, object.to_owned()))
    .collect();
    let read = latest_owners(&engine, txn, &objects).unwrap();
    let expected = [
        "bj\u{f8}rn",
        "bj\u{f8}",
        "bj\u{f8}rn",
        crate::BOOTSTRAP_SUPERUSER,
        crate::BOOTSTRAP_SUPERUSER,
        crate::BOOTSTRAP_SUPERUSER,
        "bj\u{f8}",
    ];
    assert_eq!(read.len(), objects.len() - 1);
    for ((kind, object), owner) in objects.iter().zip(expected) {
        assert_eq!(read[&(*kind, object.clone())], owner, "{kind:?} {object}");
        assert_eq!(
            object_owner(&engine, txn, *kind, object).unwrap(),
            owner,
            "{kind:?} {object}"
        );
    }
}

/// A stored owner or grantee name that is not UTF-8 is never taken for a role by the access book,
/// whatever the hash; a read of owners in one pass that reaches such a row fails, as decoding the
/// row does.
#[test]
fn a_stored_name_that_is_not_utf8_is_never_a_role() {
    use crate::ast::{ObjectKind, Privilege};
    use crate::rbac::{COLUMN_PRIVILEGE_CATALOG, OWNER_CATALOG, PRIVILEGE_CATALOG, latest_owners};

    let engine = stored_names_fixture();
    // The first `ø` of a row cut to a byte that cannot start a character.
    let spoil = |mut bytes: Vec<u8>| {
        let at = bytes.windows(2).position(|w| w == [0xc3, 0xb8]).unwrap();
        bytes[at + 1] = b'A';
        bytes
    };
    let user = STORED_NAME_USER;
    let rows = [
        (
            OWNER_CATALOG,
            text_row(&[ObjectKind::Table.as_str(), "public.t7", user]),
        ),
        (
            PRIVILEGE_CATALOG,
            text_row(&[
                user,
                ObjectKind::Table.as_str(),
                "public.t7",
                "SELECT",
                "x",
                "f",
            ]),
        ),
        (
            COLUMN_PRIVILEGE_CATALOG,
            text_row(&[user, "public.t7", "a", Privilege::Select.as_str(), "x", "f"]),
        ),
    ];
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    for (catalog, row) in rows {
        let id = engine.lookup_table_as_of(txn, catalog).unwrap().unwrap().id;
        engine.insert(txn, id, &spoil(row)).unwrap();
    }
    engine.commit(txn).unwrap();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    assert_stored_name_books(&engine, txn);
    let objects = [(ObjectKind::Table, "public.t1".to_owned())];
    assert!(latest_owners(&engine, txn, &objects).is_err());
}

/// The keys `information_schema` views build per row are those tables and routines are owned and
/// granted under, and a superuser's views build none.
#[test]
fn the_keys_views_build_are_those_objects_are_granted_under() {
    use super::info_access::ObjectKeys;
    use crate::rbac::AccessBook;

    let engine = MockEngine::new();
    run("CREATE ROLE erin", &engine).unwrap();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let book = AccessBook::load(&engine, txn, "erin").unwrap();
    let mut keys = ObjectKeys::new(&book);
    for (schema, name) in [
        ("public", "t"),
        ("app", "t"),
        ("a.b", "bj\u{f8}rn"),
        ("app", ""),
    ] {
        assert_eq!(
            keys.table(schema, name),
            Some(format!("{schema}.{name}").as_str())
        );
        assert_eq!(
            keys.routine(schema, name),
            Some(super::function::routine_key(schema, name).as_str())
        );
    }
    let root = AccessBook::load(&engine, txn, crate::BOOTSTRAP_SUPERUSER).unwrap();
    let mut keys = ObjectKeys::new(&root);
    assert_eq!(keys.table("app", "t"), None);
    assert_eq!(keys.routine("app", "f"), None);
    assert!(keys.sees_table(&root, "app", "t"));
    assert!(keys.sees_table_rules(&root, "app", "t"));
    assert!(
        keys.owns_definition(&mut root.definitions(&engine, txn), "app", "t")
            .unwrap()
    );
}

/// A connection builds a catalog per statement, so a grant taken back inside a transaction reaches
/// the next statement of that transaction, for a statement that was allowed before.
#[test]
fn a_revoke_reaches_the_next_statement_of_the_transaction() {
    let engine = grants_fixture();
    let allowed = "UPDATE wide SET c1 = c2 WHERE id = 1";
    column_grant_reads(&engine, "restricted", allowed);
    run("REVOKE SELECT (c2) ON wide FROM restricted", &engine).unwrap();
    let catalog = super::SessionCatalog::new(
        &engine,
        TxnId(1),
        "restricted",
        crate::search_path_schemas(None),
        &HashMap::new(),
    );
    let refused = analyze(parse(allowed).unwrap(), &catalog).unwrap_err();
    assert!(matches!(refused, Error::PermissionDenied(_)), "{refused:?}");
}

/// A sequence an earlier release left with no owner row is recorded once, when this build first
/// opens the database, and keeps its built-in grants; a name the record does not hold does not.
#[test]
fn the_sequences_that_predate_owner_records_are_recorded_once() {
    use nusadb_btree::BtreeEngine;
    use nusadb_core::engine::SequenceDef;

    let engine = BtreeEngine::new();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let def = SequenceDef {
        name: "old_s".to_owned(),
        start: 1,
        increment: 1,
        min_value: 1,
        max_value: i64::MAX,
        cycle: false,
    };
    engine.create_sequence(txn, &def).unwrap();
    super::seqcatalog::record(&engine, txn, &def).unwrap();
    engine.commit(txn).unwrap();
    // Before the record exists, no sequence counts as an earlier release's.
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    assert!(!crate::rbac::is_legacy_sequence(&engine, txn, "old_s").unwrap());
    assert!(!crate::rbac::is_legacy_sequence(&engine, txn, "later_s").unwrap());
    engine.commit(txn).unwrap();
    assert_eq!(
        super::seqcatalog::note_legacy_sequences(&engine).unwrap(),
        Some(1)
    );
    assert_eq!(
        super::seqcatalog::note_legacy_sequences(&engine).unwrap(),
        None
    );
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    assert!(crate::rbac::is_legacy_sequence(&engine, txn, "old_s").unwrap());
    assert!(!crate::rbac::is_legacy_sequence(&engine, txn, "later_s").unwrap());
    engine.commit(txn).unwrap();
}

/// The record is taken, with an index, when an index of an earlier release already holds the name
/// its index would take; the record reads through the index it got.
#[test]
fn the_record_of_earlier_sequences_takes_a_free_index_name() {
    use nusadb_btree::BtreeEngine;
    use nusadb_core::engine::{ColumnDef, IndexDef, IndexKind, SequenceDef};

    let engine = BtreeEngine::new();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let table = engine
        .create_table(
            txn,
            &TableDef {
                schema: "public".to_owned(),
                name: "bt".to_owned(),
                columns: vec![ColumnDef {
                    name: "a".to_owned(),
                    ty: ColumnType::Int,
                    nullable: true,
                }],
            },
        )
        .unwrap();
    for name in [
        "nusadb_legacy_sequences_name",
        "nusadb_legacy_sequences_name1",
    ] {
        engine
            .create_index(
                txn,
                &IndexDef {
                    name: name.to_owned(),
                    table,
                    columns: vec!["a".to_owned()],
                    key_exprs: Vec::new(),
                    predicate: None,
                    include: Vec::new(),
                    kind: IndexKind::BTree,
                    unique: false,
                },
            )
            .unwrap();
    }
    let def = SequenceDef {
        name: "old_s".to_owned(),
        start: 1,
        increment: 1,
        min_value: 1,
        max_value: i64::MAX,
        cycle: false,
    };
    engine.create_sequence(txn, &def).unwrap();
    engine.commit(txn).unwrap();
    assert_eq!(
        super::seqcatalog::note_legacy_sequences_among(&engine, &["old_s".to_owned()]).unwrap(),
        Some(1)
    );
    let record = engine
        .lookup_table(crate::rbac::LEGACY_SEQUENCE_CATALOG)
        .unwrap()
        .unwrap()
        .id;
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let indexes: Vec<String> = engine
        .list_indexes_as_of(txn, record)
        .unwrap()
        .into_iter()
        .map(|i| i.name)
        .collect();
    assert_eq!(indexes, ["nusadb_legacy_sequences_name2"]);
    assert!(crate::rbac::is_legacy_sequence(&engine, txn, "old_s").unwrap());
    assert!(!crate::rbac::is_legacy_sequence(&engine, txn, "later_s").unwrap());
    engine.commit(txn).unwrap();
}

/// When the database opens again, a sequence with no owner that the record of earlier sequences
/// does not hold is settled: one the sequence catalog names (an earlier release made it, on a return
/// to that release) joins the record, and one no catalog names is kept, closed to all but
/// superusers, and reported again at every open. A sequence with an owner stays as it is.
#[test]
fn sequences_without_an_owner_are_settled_when_the_database_opens() {
    use nusadb_btree::BtreeEngine;
    use nusadb_core::engine::SequenceDef;

    let def = |name: &str| SequenceDef {
        name: name.to_owned(),
        start: 1,
        increment: 1,
        min_value: 1,
        max_value: i64::MAX,
        cycle: false,
    };
    let engine = BtreeEngine::new();
    assert_eq!(
        super::seqcatalog::note_legacy_sequences(&engine).unwrap(),
        Some(0)
    );
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    engine.create_sequence(txn, &def("orphan")).unwrap();
    engine.create_sequence(txn, &def("made_on_old")).unwrap();
    super::seqcatalog::record(&engine, txn, &def("made_on_old")).unwrap();
    engine.create_sequence(txn, &def("mine")).unwrap();
    super::seqcatalog::record(&engine, txn, &def("mine")).unwrap();
    crate::rbac::set_owner(
        &engine,
        txn,
        crate::ast::ObjectKind::Sequence,
        "mine",
        "alice",
    )
    .unwrap();
    engine.commit(txn).unwrap();

    let existing = engine.sequence_names().unwrap();
    let settled = super::seqcatalog::settle_unowned_sequences(&engine, &existing).unwrap();
    assert_eq!(settled.recorded, ["made_on_old"]);
    assert_eq!(settled.closed, ["orphan"]);
    assert!(engine.lookup_sequence("orphan").unwrap().is_some());
    assert!(engine.lookup_sequence("mine").unwrap().is_some());
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    assert!(crate::rbac::is_legacy_sequence(&engine, txn, "made_on_old").unwrap());
    assert!(!crate::rbac::is_legacy_sequence(&engine, txn, "mine").unwrap());
    assert!(!crate::rbac::is_legacy_sequence(&engine, txn, "orphan").unwrap());
    engine.commit(txn).unwrap();
    // Settled once, only the kept sequence is named again at the next open.
    let existing = engine.sequence_names().unwrap();
    assert_eq!(
        super::seqcatalog::settle_unowned_sequences(&engine, &existing).unwrap(),
        super::seqcatalog::SettledSequences {
            recorded: Vec::new(),
            closed: vec!["orphan".to_owned()],
        }
    );
}

/// Before the record of earlier sequences exists, nothing is settled: the first open records them.
#[test]
fn nothing_is_settled_before_the_record_exists() {
    use nusadb_btree::BtreeEngine;
    use nusadb_core::engine::SequenceDef;

    let engine = BtreeEngine::new();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let def = SequenceDef {
        name: "bare".to_owned(),
        start: 1,
        increment: 1,
        min_value: 1,
        max_value: i64::MAX,
        cycle: false,
    };
    engine.create_sequence(txn, &def).unwrap();
    engine.commit(txn).unwrap();
    let existing = engine.sequence_names().unwrap();
    assert_eq!(
        super::seqcatalog::settle_unowned_sequences(&engine, &existing).unwrap(),
        super::seqcatalog::SettledSequences::default()
    );
    assert!(engine.lookup_sequence("bare").unwrap().is_some());
}

/// A release without the sequence catalog, run again on a database this one has opened, creates
/// sequences that no catalog lists and no owner row names. Opening the database again keeps every
/// one of them with its value: a standalone one stays usable by superusers only, and one a `SERIAL`
/// column's default draws from joins the record, as its table's default shows it committed.
#[test]
fn sequences_of_a_release_without_the_sequence_catalog_are_kept() {
    use nusadb_btree::BtreeEngine;
    use nusadb_core::engine::SequenceDef;

    let def = |name: &str| SequenceDef {
        name: name.to_owned(),
        start: 1,
        increment: 1,
        min_value: 1,
        max_value: i64::MAX,
        cycle: false,
    };
    let engine = BtreeEngine::new();
    assert_eq!(
        super::seqcatalog::note_legacy_sequences(&engine).unwrap(),
        Some(0)
    );
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let plain = engine.create_sequence(txn, &def("made_there")).unwrap();
    engine.create_sequence(txn, &def("t_id_seq")).unwrap();
    super::coldefault::store_defaults(
        "t",
        &[(
            "id".to_owned(),
            super::coldefault::serial_default_sql("t_id_seq"),
        )],
        &engine,
        txn,
    )
    .unwrap();
    engine.commit(txn).unwrap();
    engine.sequence_set(plain, 500).unwrap();

    let existing = engine.sequence_names().unwrap();
    let settled = super::seqcatalog::settle_unowned_sequences(&engine, &existing).unwrap();
    assert_eq!(settled.recorded, ["t_id_seq"]);
    assert_eq!(settled.closed, ["made_there"]);
    assert_eq!(engine.lookup_sequence("made_there").unwrap(), Some(plain));
    assert_eq!(engine.sequence_next(plain).unwrap(), 501);
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    assert!(crate::rbac::is_legacy_sequence(&engine, txn, "t_id_seq").unwrap());
    assert!(!crate::rbac::is_legacy_sequence(&engine, txn, "made_there").unwrap());
    engine.commit(txn).unwrap();
}

/// A sequence of `name` that starts at 1 and counts up by 1.
fn plain_sequence(name: &str) -> nusadb_core::engine::SequenceDef {
    nusadb_core::engine::SequenceDef {
        name: name.to_owned(),
        start: 1,
        increment: 1,
        min_value: 1,
        max_value: i64::MAX,
        cycle: false,
    }
}

/// The rows of the catalog of sequences sessions noted creating in their temporary schemas.
fn noted_sequence_rows(engine: &nusadb_btree::BtreeEngine) -> usize {
    let Some(catalog) = engine.lookup_table("nusadb_temp_sequences").unwrap() else {
        return 0;
    };
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let mut scan = engine.scan(txn, catalog.id).unwrap();
    let mut rows = 0;
    while scan.try_next().unwrap().is_some() {
        rows += 1;
    }
    drop(scan);
    engine.commit(txn).unwrap();
    rows
}

/// As a database opens, a sequence in a temporary schema that no record names is dropped only when
/// a session noted creating it there and nothing committed it since: no owner, no record of the
/// sequences of earlier releases, no row of the sequence catalog, no column default, no schema it
/// is filed in (here the default one, as for a sequence named `"nusadb_temp_9.filed"`). One that no
/// session noted is kept with its value whatever catalogs miss it, as a
/// release before 0.1.0-beta.11 leaves every sequence it commits.
#[test]
fn only_a_noted_sequence_that_nothing_committed_is_dropped_as_a_database_opens() {
    use nusadb_btree::BtreeEngine;

    let engine = BtreeEngine::new();
    assert_eq!(
        super::seqcatalog::note_legacy_sequences(&engine).unwrap(),
        Some(0)
    );
    let schema = "nusadb_temp_9";
    let key = |name: &str| format!("{schema}.{name}");
    let names = [
        "legacy",
        "catalogued",
        "drawn",
        "owned",
        "filed",
        "left",
        "unnoted",
    ];
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    for name in names {
        engine
            .create_sequence(txn, &plain_sequence(&key(name)))
            .unwrap();
    }
    crate::rbac::add_legacy_sequences(&engine, txn, &[key("legacy")]).unwrap();
    super::seqcatalog::record(&engine, txn, &plain_sequence(&key("catalogued"))).unwrap();
    super::coldefault::store_defaults(
        "t",
        &[(
            "id".to_owned(),
            super::coldefault::serial_default_sql(&key("drawn")),
        )],
        &engine,
        txn,
    )
    .unwrap();
    crate::rbac::set_owner(
        &engine,
        txn,
        crate::ast::ObjectKind::Sequence,
        &key("owned"),
        "alice",
    )
    .unwrap();
    super::object_schema::record(
        &engine,
        txn,
        super::object_schema::SEQUENCE,
        &key("filed"),
        nusadb_core::PUBLIC_SCHEMA,
    )
    .unwrap();
    engine.commit(txn).unwrap();
    let unnoted = engine.lookup_sequence(&key("unnoted")).unwrap().unwrap();
    engine.sequence_set(unnoted, 41).unwrap();
    let creating = engine.begin(IsolationLevel::default()).unwrap();
    for name in names.iter().filter(|name| **name != "unnoted") {
        super::temp_leftovers::note_sequence(&engine, creating, schema, &key(name));
    }
    engine.commit(creating).unwrap();
    assert_eq!(noted_sequence_rows(&engine), names.len() - 1);

    let found =
        super::purge_dead_temporary_schemas(&engine, &engine.sequence_names().unwrap()).unwrap();
    assert_eq!(found.uncommitted, [key("left")]);
    assert!(engine.lookup_sequence(&key("left")).unwrap().is_none());
    for name in names.iter().filter(|name| **name != "left") {
        assert!(
            engine.lookup_sequence(&key(name)).unwrap().is_some(),
            "{name}"
        );
    }
    assert_eq!(engine.sequence_next(unnoted).unwrap(), 42);
    // Every creation the notes name has ended, so they are gone once read.
    assert_eq!(noted_sequence_rows(&engine), 0);
    assert_eq!(
        super::purge_dead_temporary_schemas(&engine, &engine.sequence_names().unwrap())
            .unwrap()
            .uncommitted,
        Vec::<String>::new()
    );
}

/// Under the prefix of a recorded temporary schema, a sequence a session noted creating that nothing
/// committed goes with the schema's entries. A sequence no session noted there (a release before
/// 0.1.0-beta.11 made it after the process stopped), or a noted one something committed since,
/// keeps the schema's entries, and itself, as they are; a noted one nothing committed still goes.
/// Of the entries kept, a sequence a committed creation filed in the schema stays too.
#[test]
fn a_dead_schema_keeps_its_entries_for_a_sequence_no_session_noted() {
    use nusadb_btree::BtreeEngine;

    let engine = BtreeEngine::new();
    assert_eq!(
        super::seqcatalog::note_legacy_sequences(&engine).unwrap(),
        Some(0)
    );
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    for schema in ["nusadb_temp_1", "nusadb_temp_2", "nusadb_temp_3"] {
        super::temp_leftovers::record(&engine, txn, schema).unwrap();
    }
    for key in [
        "nusadb_temp_1.left",
        "nusadb_temp_2.invoice_no",
        "nusadb_temp_2.left",
        "nusadb_temp_2.counted",
        "nusadb_temp_2.filed",
        "nusadb_temp_3.s",
    ] {
        engine.create_sequence(txn, &plain_sequence(key)).unwrap();
    }
    // A sequence a committed creation filed in the schema.
    super::object_schema::record(
        &engine,
        txn,
        super::object_schema::SEQUENCE,
        "nusadb_temp_2.filed",
        "nusadb_temp_2",
    )
    .unwrap();
    super::seqcatalog::record(&engine, txn, &plain_sequence("nusadb_temp_3.s")).unwrap();
    super::seqcatalog::record(&engine, txn, &plain_sequence("nusadb_temp_2.counted")).unwrap();
    engine.commit(txn).unwrap();
    let creating = engine.begin(IsolationLevel::default()).unwrap();
    super::temp_leftovers::note_sequence(&engine, creating, "nusadb_temp_1", "nusadb_temp_1.left");
    super::temp_leftovers::note_sequence(&engine, creating, "nusadb_temp_2", "nusadb_temp_2.left");
    // Noted, and committed since: it stays with the kept entries of its schema.
    super::temp_leftovers::note_sequence(
        &engine,
        creating,
        "nusadb_temp_2",
        "nusadb_temp_2.counted",
    );
    super::temp_leftovers::note_sequence(&engine, creating, "nusadb_temp_3", "nusadb_temp_3.s");
    engine.commit(creating).unwrap();

    let found =
        super::purge_dead_temporary_schemas(&engine, &engine.sequence_names().unwrap()).unwrap();
    assert_eq!(found.cleared, ["nusadb_temp_1"]);
    assert_eq!(
        found.kept,
        [
            (
                "nusadb_temp_2".to_owned(),
                vec![
                    "nusadb_temp_2.counted".to_owned(),
                    "nusadb_temp_2.invoice_no".to_owned()
                ]
            ),
            (
                "nusadb_temp_3".to_owned(),
                vec!["nusadb_temp_3.s".to_owned()]
            ),
        ]
    );
    // The noted sequence nothing committed goes even where the schema's entries are kept.
    assert_eq!(found.uncommitted, ["nusadb_temp_2.left"]);
    for key in ["nusadb_temp_1.left", "nusadb_temp_2.left"] {
        assert!(engine.lookup_sequence(key).unwrap().is_none(), "{key}");
    }
    for key in [
        "nusadb_temp_2.invoice_no",
        "nusadb_temp_2.counted",
        "nusadb_temp_2.filed",
        "nusadb_temp_3.s",
    ] {
        assert!(engine.lookup_sequence(key).unwrap().is_some(), "{key}");
    }
    // Nothing is left for a later open to take for a namesake.
    let again =
        super::purge_dead_temporary_schemas(&engine, &engine.sequence_names().unwrap()).unwrap();
    assert!(again.uncommitted.is_empty(), "{again:?}");
    assert_eq!(again.kept, found.kept);
}

/// A note lasts while its creation may still be open: a later transaction of the session drops the
/// notes of the earlier ones for the schema, and the end of the session drops the rest.
#[test]
fn the_notes_of_ended_creations_are_dropped() {
    use nusadb_btree::BtreeEngine;

    let engine = BtreeEngine::new();
    let first = engine.begin(IsolationLevel::default()).unwrap();
    super::temp_leftovers::note_sequence(&engine, first, "nusadb_temp_1", "nusadb_temp_1.a");
    super::temp_leftovers::note_sequence(&engine, first, "nusadb_temp_1", "nusadb_temp_1.b");
    super::temp_leftovers::note_sequence(&engine, first, "nusadb_temp_2", "nusadb_temp_2.a");
    engine.commit(first).unwrap();
    assert_eq!(noted_sequence_rows(&engine), 3);
    let second = engine.begin(IsolationLevel::default()).unwrap();
    super::temp_leftovers::note_sequence(&engine, second, "nusadb_temp_1", "nusadb_temp_1.c");
    engine.commit(second).unwrap();
    assert_eq!(noted_sequence_rows(&engine), 2);
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    super::temp_leftovers::forget_sequences(&engine, txn, "nusadb_temp_2").unwrap();
    engine.commit(txn).unwrap();
    assert_eq!(noted_sequence_rows(&engine), 1);
}

/// A sequence an earlier release created without recording it in any catalog the SQL layer reads
/// is found through the engine's own list, and kept open like the others.
#[test]
fn a_sequence_no_catalog_names_is_recorded_from_the_engines_list() {
    use nusadb_btree::BtreeEngine;
    use nusadb_core::engine::SequenceDef;

    let engine = BtreeEngine::new();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    for name in ["bare_s", "app.other_s"] {
        let def = SequenceDef {
            name: name.to_owned(),
            start: 1,
            increment: 1,
            min_value: 1,
            max_value: i64::MAX,
            cycle: false,
        };
        engine.create_sequence(txn, &def).unwrap();
    }
    engine.commit(txn).unwrap();
    let existing = engine.sequence_names().unwrap();
    assert_eq!(
        super::seqcatalog::note_legacy_sequences_among(&engine, &existing).unwrap(),
        Some(2)
    );
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    assert!(crate::rbac::is_legacy_sequence(&engine, txn, "bare_s").unwrap());
    assert!(crate::rbac::is_legacy_sequence(&engine, txn, "app.other_s").unwrap());
    assert!(!crate::rbac::is_legacy_sequence(&engine, txn, "later_s").unwrap());
    engine.commit(txn).unwrap();
}

/// A catalog another transaction made after this one looked for it is a conflict the statement can
/// retry (`40001`), not an internal error: two first statements of a fresh database both make the
/// catalogs they need.
#[test]
fn a_catalog_made_meanwhile_by_another_transaction_is_a_retryable_conflict() {
    let engine = nusadb_btree::BtreeEngine::new();
    let def = nusadb_core::engine::TableDef {
        schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
        name: "nusadb_probe_catalog".to_owned(),
        columns: vec![nusadb_core::engine::ColumnDef {
            name: "a".to_owned(),
            ty: nusadb_core::engine::ColumnType::Text,
            nullable: false,
        }],
    };
    let first = engine.begin(IsolationLevel::default()).unwrap();
    super::create_catalog_table(&engine, first, &def).unwrap();
    engine.commit(first).unwrap();
    let second = engine.begin(IsolationLevel::default()).unwrap();
    let err = super::create_catalog_table(&engine, second, &def).unwrap_err();
    assert_eq!(err.sqlstate(), "40001", "{err}");
    engine.rollback(second).unwrap();
}

/// Materialized views recorded as reading one another, as an earlier build of this release let
/// `CREATE OR REPLACE MATERIALIZED VIEW` record them, are left alone as the database opens, refuse a
/// drop without `CASCADE`, and are each dropped once with it.
#[test]
fn materialized_views_recorded_as_reading_one_another_drop_with_cascade() {
    use nusadb_btree::BtreeEngine;

    struct Cat<'a>(&'a BtreeEngine);
    impl Catalog for Cat<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            self.0.lookup_table(name).map_err(Into::into)
        }
    }

    let engine = BtreeEngine::new();
    let mut session = crate::Session::new(&engine);
    let mut sql = |sql: &str| {
        analyze(parse(sql)?, &Cat(&engine)).and_then(|logical| session.execute(plan(logical)))
    };
    for statement in [
        "CREATE TABLE t (a INT)",
        "CREATE MATERIALIZED VIEW mva AS SELECT a FROM t",
        "CREATE MATERIALIZED VIEW mvb AS SELECT a FROM mva",
        "CREATE MATERIALIZED VIEW mvc AS SELECT a FROM mvb",
    ] {
        sql(statement).unwrap();
    }
    let id = |name: &str| engine.lookup_table(name).unwrap().unwrap().id;
    let bound = |name: &str| crate::planner::BoundTable {
        id: id(name),
        schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
        name: name.to_owned(),
    };
    // mva reads mvc, which reads mvb, which reads mva.
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    super::matview_tables::record(&engine, txn, id("mva"), "mva", &[bound("mvc")], &[]).unwrap();
    engine.commit(txn).unwrap();

    assert_eq!(
        super::settle_materialized_views(&engine).unwrap(),
        super::SettledMatviews::default()
    );
    for view in ["mva", "mvb", "mvc"] {
        let err = sql(&format!("DROP MATERIALIZED VIEW {view}")).unwrap_err();
        assert_eq!(err.sqlstate(), "2BP01", "{view}: {err}");
    }
    sql("DROP MATERIALIZED VIEW mvb CASCADE").unwrap();
    for view in ["mva", "mvb", "mvc"] {
        assert!(engine.lookup_table(view).unwrap().is_none(), "{view}");
    }
    let rows = sql("SELECT count(*) FROM nusadb_matview_tables").unwrap();
    assert_eq!(rows_of(rows).1, vec![vec![Value::Int(0)]]);
    sql("DROP TABLE t").unwrap();
}

/// The record of what materialized views read is found through its indexes, and a record an
/// earlier build of this release made without them is read by a scan until the database opens,
/// which gives it the indexes, filled from its rows.
#[test]
fn the_record_of_what_materialized_views_read_is_indexed_as_the_database_opens() {
    use nusadb_btree::BtreeEngine;

    struct Cat<'a>(&'a BtreeEngine);
    impl Catalog for Cat<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            self.0.lookup_table(name).map_err(Into::into)
        }
    }

    let engine = BtreeEngine::new();
    let mut session = crate::Session::new(&engine);
    let mut sql = |sql: &str| {
        analyze(parse(sql)?, &Cat(&engine)).and_then(|logical| session.execute(plan(logical)))
    };
    for statement in [
        "CREATE TABLE t (a INT)",
        "CREATE TABLE u (a INT)",
        "CREATE MATERIALIZED VIEW mva AS SELECT a FROM t",
        "CREATE MATERIALIZED VIEW mvb AS SELECT a FROM mva",
    ] {
        sql(statement).unwrap();
    }
    let catalog = engine
        .lookup_table("nusadb_matview_tables")
        .unwrap()
        .unwrap();
    let indexes = || {
        let mut names: Vec<String> = engine
            .list_indexes(catalog.id)
            .unwrap()
            .into_iter()
            .map(|def| def.name)
            .collect();
        names.sort();
        names
    };
    let made = [
        "nusadb_matview_tables_read".to_owned(),
        "nusadb_matview_tables_view".to_owned(),
    ];
    assert_eq!(indexes(), made);
    // As an earlier build left it.
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    for name in &made {
        let id = engine.lookup_index(name).unwrap().unwrap();
        engine.drop_index(txn, id).unwrap();
    }
    engine.commit(txn).unwrap();
    assert!(indexes().is_empty());
    for statement in ["DROP TABLE t", "DROP MATERIALIZED VIEW mva"] {
        let err = sql(statement).unwrap_err();
        assert_eq!(err.sqlstate(), "2BP01", "{statement}: {err}");
    }
    sql("DROP TABLE u").unwrap();

    super::settle_materialized_views(&engine).unwrap();
    assert_eq!(indexes(), made);
    for statement in ["DROP TABLE t", "DROP MATERIALIZED VIEW mva"] {
        let err = sql(statement).unwrap_err();
        assert_eq!(err.sqlstate(), "2BP01", "{statement}: {err}");
    }
    sql("CREATE OR REPLACE MATERIALIZED VIEW mva AS SELECT a + 1 AS a FROM t").unwrap();
    let err = sql("DROP MATERIALIZED VIEW mva").unwrap_err();
    assert_eq!(err.sqlstate(), "2BP01", "{err}");
    sql("REFRESH MATERIALIZED VIEW mvb").unwrap();
    sql("DROP TABLE t CASCADE").unwrap();
    for view in ["mva", "mvb"] {
        assert!(engine.lookup_table(view).unwrap().is_none(), "{view}");
    }
    let rows = sql("SELECT count(*) FROM nusadb_matview_tables").unwrap();
    assert_eq!(rows_of(rows).1, vec![vec![Value::Int(0)]]);
}

/// `DROP TABLE` refuses a materialized view (`42809`), and `DROP MATERIALIZED VIEW` frees a name an
/// earlier release left a definition under without its backing table: dropped with `DROP TABLE`,
/// or renamed away with `ALTER TABLE`. The name can be created again after.
#[test]
fn a_materialized_view_is_dropped_only_as_one_and_a_name_left_behind_is_freed() {
    use nusadb_btree::BtreeEngine;

    struct Cat<'a>(&'a BtreeEngine);
    impl Catalog for Cat<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            self.0.lookup_table(name).map_err(Into::into)
        }
    }

    let engine = BtreeEngine::new();
    let mut session = crate::Session::new(&engine);
    let mut sql = |sql: &str| {
        analyze(parse(sql)?, &Cat(&engine)).and_then(|logical| session.execute(plan(logical)))
    };
    for statement in [
        "CREATE TABLE t (a INT)",
        "CREATE TABLE u (a INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE MATERIALIZED VIEW dropped AS SELECT a FROM t",
        "CREATE MATERIALIZED VIEW renamed AS SELECT a FROM t",
    ] {
        sql(statement).unwrap();
    }
    for statement in [
        "DROP TABLE dropped",
        "DROP TABLE IF EXISTS dropped",
        "DROP TABLE dropped CASCADE",
        "DROP TABLE u, dropped",
    ] {
        let err = sql(statement).unwrap_err();
        assert_eq!(err.sqlstate(), "42809", "{statement}: {err}");
        assert!(err.to_string().contains("DROP MATERIALIZED VIEW"), "{err}");
    }
    assert!(engine.lookup_table("u").unwrap().is_some());
    assert!(engine.lookup_table("dropped").unwrap().is_some());

    // What an earlier release left: the definitions, without the backing tables of their names.
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    let backing = engine.lookup_table("dropped").unwrap().unwrap();
    engine.drop_table(txn, backing.id).unwrap();
    let backing = engine.lookup_table("renamed").unwrap().unwrap();
    engine
        .alter_table(
            txn,
            backing.id,
            &nusadb_core::AlterOp::RenameTable {
                name: "renamed2".to_owned(),
            },
        )
        .unwrap();
    engine.commit(txn).unwrap();
    for name in ["dropped", "renamed"] {
        let err = sql(&format!("CREATE TABLE {name} (a INT)")).unwrap_err();
        assert_eq!(err.sqlstate(), "42P07", "{name}: {err}");
        sql(&format!("DROP MATERIALIZED VIEW {name}")).unwrap();
        let err = sql(&format!("DROP MATERIALIZED VIEW {name}")).unwrap_err();
        assert_eq!(err.sqlstate(), "42P01", "{name}: {err}");
        sql(&format!(
            "CREATE MATERIALIZED VIEW {name} AS SELECT a FROM t"
        ))
        .unwrap();
        let (_, rows) = rows_of(sql(&format!("SELECT a FROM {name}")).unwrap());
        assert_eq!(rows, vec![vec![Value::Int(1)]], "{name}");
    }
    // The renamed backing table is a table of its own now.
    sql("DROP TABLE renamed2").unwrap();
}

/// A materialized view's creation goes ahead only over the tables and plain views its body was
/// analyzed over: one dropped after the analysis is gone (`42P01`), and one dropped and made again
/// under its name after the analysis, even before the statement's snapshot was taken, is another
/// relation (`40001`). Neither is an internal error.
#[test]
fn a_materialized_view_is_created_only_over_the_views_its_body_was_analyzed_over() {
    use nusadb_btree::BtreeEngine;

    let engine = BtreeEngine::new();
    let analyzed = |sql: &str| {
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        let planned =
            plan(analyze(parse(sql).unwrap(), &super::ExecCatalog::new(&engine, txn)).unwrap());
        engine.commit(txn).unwrap();
        planned
    };
    let run = |sql: &str| execute(analyzed(sql), &engine);
    for sql in [
        "CREATE TABLE t (x INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE VIEW v AS SELECT x FROM t",
        "CREATE VIEW w AS SELECT x FROM v",
        "CREATE TABLE u (x INT)",
    ] {
        run(sql).unwrap();
    }
    let create = analyzed("CREATE MATERIALIZED VIEW m AS SELECT x FROM w");
    run("CREATE OR REPLACE VIEW v AS SELECT 666 AS x").unwrap();
    let err = execute(create, &engine).unwrap_err();
    assert_eq!(err.sqlstate(), "40001", "{err}");
    // A table dropped after the analysis, and one dropped and made again under its name.
    let create = analyzed("CREATE MATERIALIZED VIEW m AS SELECT x FROM u");
    run("DROP TABLE u").unwrap();
    let err = execute(create, &engine).unwrap_err();
    assert_eq!(err.sqlstate(), "42P01", "{err}");
    run("CREATE TABLE u (x INT)").unwrap();
    let create = analyzed("CREATE MATERIALIZED VIEW m AS SELECT x FROM u");
    run("DROP TABLE u").unwrap();
    run("CREATE TABLE u (x INT)").unwrap();
    let err = execute(create, &engine).unwrap_err();
    assert_eq!(err.sqlstate(), "40001", "{err}");
    let create = analyzed("CREATE MATERIALIZED VIEW m AS SELECT x FROM v");
    run("DROP VIEW w").unwrap();
    run("DROP VIEW v").unwrap();
    let err = execute(create, &engine).unwrap_err();
    assert_eq!(err.sqlstate(), "42P01", "{err}");
    assert!(engine.lookup_table("m").unwrap().is_none());
    run("CREATE VIEW v AS SELECT x FROM t").unwrap();
    run("CREATE MATERIALIZED VIEW m AS SELECT x FROM v").unwrap();
    let (_, rows) = rows_of(run("SELECT x FROM m").unwrap());
    assert_eq!(rows, vec![vec![Value::Int(1)]]);
}

/// What a stage holds is counted by the room its values and rows were allocated with: a vector by
/// its elements, a row by every slot it was allocated for, not only the ones in use.
#[test]
fn a_value_and_a_row_are_counted_by_what_they_were_allocated_with() {
    let vector = Value::Vector(vec![0.5_f32; 1000]);
    assert!(
        super::ops::value_bytes(&vector) >= 1000 * std::mem::size_of::<f32>(),
        "{}",
        super::ops::value_bytes(&vector)
    );
    let mut row: super::Row = Vec::with_capacity(64);
    row.push(Value::Int(1));
    assert!(
        super::ops::row_bytes(&row) >= 64 * std::mem::size_of::<Value>(),
        "{}",
        super::ops::row_bytes(&row)
    );
}

#[test]
fn version_and_server_version_report_the_release_version() {
    let engine = setup();
    let (_, rows) = rows_of(run("SELECT version()", &engine).unwrap());
    assert_eq!(
        rows,
        vec![vec![Value::Text(format!("NusaDB {}", crate::VERSION))]]
    );
    let (_, rows) = rows_of(run("SELECT current_setting('server_version')", &engine).unwrap());
    assert_eq!(rows, vec![vec![Value::Text(crate::VERSION.to_owned())]]);
}

// --- ON CONFLICT against a key committed after the statement's snapshot ---------------

/// `INSERT ... ON CONFLICT` whose key another transaction commits between the statement's
/// snapshot read and its insert: the statement never fails with a duplicate key on its own
/// arbiter. Under READ COMMITTED a `DO NOTHING` skips the row; `DO UPDATE`, and any `ON CONFLICT`
/// in a transaction that reads one snapshot, fails with `40001`. The other transaction commits
/// from a second thread while the statement is held at that point by the test hook.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one table of interleavings, each run the same way"
)]
fn on_conflict_never_reports_a_duplicate_of_its_own_arbiter_key() {
    use std::sync::mpsc;

    use nusadb_btree::BtreeEngine;

    /// Answers table lookups from the engine as of the session's transaction, as a superuser.
    struct Cat<'a>(&'a dyn StorageEngine, Option<TxnId>);
    impl Catalog for Cat<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            self.1
                .map_or_else(
                    || self.0.lookup_table(name),
                    |txn| self.0.lookup_table_as_of(txn, name),
                )
                .map_err(Into::into)
        }
    }
    fn run(
        engine: &dyn StorageEngine,
        session: &mut super::Session,
        sql: &str,
    ) -> Result<ExecutionResult, Error> {
        let logical = analyze(parse(sql)?, &Cat(engine, session.current_txn()))?;
        session.execute(plan(logical))
    }
    fn count(engine: &dyn StorageEngine, sql: &str) -> Row {
        let mut s = super::Session::new(engine);
        rows_of(run(engine, &mut s, sql).unwrap()).1.remove(0)
    }

    let tables = [
        "CREATE TABLE p (k TEXT PRIMARY KEY, n INT NOT NULL)",
        "CREATE TABLE q (id INT PRIMARY KEY, k TEXT UNIQUE, n INT NOT NULL)",
        "CREATE TABLE c (k TEXT PRIMARY KEY REFERENCES p (k), n INT NOT NULL)",
        // Arbiters that are unique indexes: over a column, over an expression, partial.
        "CREATE TABLE ui (id INT PRIMARY KEY, k TEXT, n INT NOT NULL)",
        "CREATE UNIQUE INDEX ui_k ON ui (k)",
        "CREATE TABLE ue (id INT PRIMARY KEY, k TEXT, n INT NOT NULL)",
        "CREATE UNIQUE INDEX ue_k ON ue (lower(k))",
        "CREATE TABLE up (id INT PRIMARY KEY, k TEXT, n INT NOT NULL, live BOOL NOT NULL)",
        "CREATE UNIQUE INDEX up_k ON up (k) WHERE live",
    ];
    // (table, the statement's insert, the concurrent insert, isolation, expected SQLSTATE or
    // None for success)
    let mut cases: Vec<(&str, &str, &str, &str, Option<&str>)> = vec![
        (
            "p",
            "INSERT INTO p VALUES ('{k}', 1) ON CONFLICT (k) DO NOTHING",
            "INSERT INTO p VALUES ('{k}', 7)",
            "READ COMMITTED",
            None,
        ),
        (
            "p",
            "INSERT INTO p VALUES ('{k}', 1) ON CONFLICT DO NOTHING",
            "INSERT INTO p VALUES ('{k}', 7)",
            "READ COMMITTED",
            None,
        ),
        (
            "q",
            "INSERT INTO q VALUES ({i}, '{k}', 1) ON CONFLICT (k) DO NOTHING",
            "INSERT INTO q VALUES ({j}, '{k}', 7)",
            "READ COMMITTED",
            None,
        ),
        (
            "c",
            "INSERT INTO c VALUES ('{k}', 1) ON CONFLICT (k) DO NOTHING",
            "INSERT INTO c VALUES ('{k}', 7)",
            "READ COMMITTED",
            None,
        ),
        (
            "p",
            "INSERT INTO p VALUES ('{k}', 1) ON CONFLICT (k) DO UPDATE SET n = p.n + 1",
            "INSERT INTO p VALUES ('{k}', 7)",
            "READ COMMITTED",
            Some("40001"),
        ),
        (
            "q",
            "INSERT INTO q VALUES ({i}, '{k}', 1) ON CONFLICT (k) DO UPDATE SET n = q.n + 1",
            "INSERT INTO q VALUES ({j}, '{k}', 7)",
            "READ COMMITTED",
            Some("40001"),
        ),
        (
            "c",
            "INSERT INTO c VALUES ('{k}', 1) ON CONFLICT (k) DO UPDATE SET n = c.n + 1",
            "INSERT INTO c VALUES ('{k}', 7)",
            "READ COMMITTED",
            Some("40001"),
        ),
        (
            "p",
            "INSERT INTO p VALUES ('{k}', 1) ON CONFLICT (k) DO NOTHING",
            "INSERT INTO p VALUES ('{k}', 7)",
            "REPEATABLE READ",
            Some("40001"),
        ),
        (
            "q",
            "INSERT INTO q VALUES ({i}, '{k}', 1) ON CONFLICT (k) DO NOTHING",
            "INSERT INTO q VALUES ({j}, '{k}', 7)",
            "SERIALIZABLE",
            Some("40001"),
        ),
        (
            "p",
            "INSERT INTO p VALUES ('{k}', 1) ON CONFLICT (k) DO UPDATE SET n = p.n + 1",
            "INSERT INTO p VALUES ('{k}', 7)",
            "REPEATABLE READ",
            Some("40001"),
        ),
    ];
    // Each index arbiter answers as a key constraint does: under READ COMMITTED DO NOTHING skips
    // the row and DO UPDATE fails with 40001; under one snapshot both fail with 40001.
    let index_arbiters: &[(&str, &str, &str, &str)] = &[
        (
            "ui",
            "INSERT INTO ui VALUES ({i}, '{k}', 1) ON CONFLICT (k) DO NOTHING",
            "INSERT INTO ui VALUES ({i}, '{k}', 1) ON CONFLICT (k) DO UPDATE SET n = ui.n + 1",
            "INSERT INTO ui VALUES ({j}, '{k}', 7)",
        ),
        (
            "ue",
            "INSERT INTO ue VALUES ({i}, '{k}', 1) ON CONFLICT DO NOTHING",
            "",
            "INSERT INTO ue VALUES ({j}, '{k}', 7)",
        ),
        (
            "up",
            "INSERT INTO up VALUES ({i}, '{k}', 1, true) ON CONFLICT (k) WHERE live DO NOTHING",
            "INSERT INTO up VALUES ({i}, '{k}', 1, true) ON CONFLICT (k) WHERE live \
             DO UPDATE SET n = up.n + 1",
            "INSERT INTO up VALUES ({j}, '{k}', 7, true)",
        ),
    ];
    for &(table, nothing, update, other) in index_arbiters {
        for isolation in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
            let refused = (isolation != "READ COMMITTED").then_some("40001");
            cases.push((table, nothing, other, isolation, refused));
            if !update.is_empty() {
                cases.push((table, update, other, isolation, Some("40001")));
            }
        }
    }

    let engine = BtreeEngine::new();
    let mut setup = super::Session::new(&engine);
    for ddl in tables {
        run(&engine, &mut setup, ddl).unwrap();
    }
    for (n, &(table, stmt, other, isolation, expected)) in cases.iter().enumerate() {
        let key = format!("k{n}");
        let fill = |sql: &str| {
            sql.replace("{k}", &key)
                .replace("{i}", &(2 * n).to_string())
                .replace("{j}", &(2 * n + 1).to_string())
        };
        let (stmt, other) = (fill(stmt), fill(other));
        if table == "c" {
            run(
                &engine,
                &mut setup,
                &format!("INSERT INTO p VALUES ('{key}', 0)"),
            )
            .unwrap();
        }
        let outcome = std::thread::scope(|scope| {
            let (go, wait_go) = mpsc::channel::<()>();
            let (done, wait_done) = mpsc::channel::<()>();
            let engine_ref = &engine;
            let other_sql = other.clone();
            let concurrent = scope.spawn(move || {
                wait_go.recv().unwrap();
                let mut b = super::Session::new(engine_ref);
                run(engine_ref, &mut b, &other_sql).unwrap();
                done.send(()).unwrap();
            });
            super::dml::AFTER_CONFLICT_SNAPSHOT.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    go.send(()).unwrap();
                    wait_done.recv().unwrap();
                }));
            });
            let mut a = super::Session::new(&engine);
            run(
                &engine,
                &mut a,
                &format!("BEGIN ISOLATION LEVEL {isolation}"),
            )
            .unwrap();
            let result = run(&engine, &mut a, &stmt)
                .and_then(|_| run(&engine, &mut a, "COMMIT"))
                .map(|_| ());
            if result.is_err() {
                run(&engine, &mut a, "ROLLBACK").unwrap();
            }
            concurrent.join().unwrap();
            result
        });
        let hook_left = super::dml::AFTER_CONFLICT_SNAPSHOT.with(|h| h.borrow_mut().take());
        assert!(hook_left.is_none(), "{stmt}: the hook never ran");
        match expected {
            None => assert!(outcome.is_ok(), "{stmt} ({isolation}): {outcome:?}"),
            Some(code) => {
                let err = outcome.expect_err(&stmt);
                assert_eq!(err.sqlstate(), code, "{stmt} ({isolation}): {err}");
            },
        }
        // The concurrent row is the one kept, untouched.
        let row = count(
            &engine,
            &format!("SELECT count(*), max(n) FROM {table} WHERE k = '{key}'"),
        );
        assert_eq!(row, vec![Value::Int(1), Value::Int(7)], "{stmt}");
    }
}

// --- Index reads whose bounds are known only when the statement runs ---------------------

/// A `WHERE` comparing an indexed column with `now()` is read through the index once the statement
/// runs, and the read is a stream: a `LIMIT` or `EXISTS` above stops it after the rows it takes,
/// instead of the whole range being read first.
#[test]
fn a_now_bound_index_read_stops_at_the_limit() {
    use nusadb_btree::BtreeEngine;

    use super::scan::INDEX_ROWS_READ;

    /// Answers table lookups from the engine as a superuser, with no index (the planner keeps the
    /// full scan; the executor narrows it).
    struct Cat<'a>(&'a dyn StorageEngine);
    impl Catalog for Cat<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            self.0.lookup_table(name).map_err(Into::into)
        }
    }
    let engine = BtreeEngine::new();
    let mut session = super::Session::new(&engine);
    let mut run = |sql: &str| {
        let logical = analyze(parse(sql)?, &Cat(&engine))?;
        session.execute(plan(logical))
    };
    for sql in [
        "CREATE TABLE ev (id INT PRIMARY KEY, at TIMESTAMPTZ NOT NULL, kind INT NOT NULL)",
        "INSERT INTO ev SELECT g, now() - g * interval '1 minute', g % 7 \
         FROM generate_series(1, 20000) g",
        "CREATE INDEX ev_at ON ev (at)",
        "ANALYZE ev",
    ] {
        run(sql).unwrap();
    }
    // The bound keeps 2000 rows: the index is taken, and the reads stop long before its end.
    let window = "at > now() - interval '2000 minutes'";
    for (sql, want) in [
        (format!("SELECT id FROM ev WHERE {window} LIMIT 3"), 3),
        (
            format!("SELECT id FROM ev WHERE {window} AND kind = 1 LIMIT 2"),
            2,
        ),
        (format!("SELECT 1 FROM ev WHERE {window} LIMIT 1"), 1),
    ] {
        INDEX_ROWS_READ.with(|n| n.set(0));
        let (_, rows) = rows_of(run(&sql).unwrap());
        let read = INDEX_ROWS_READ.with(std::cell::Cell::get);
        assert_eq!(rows.len(), want, "{sql}");
        assert!(read > 0, "{sql}: the index was not read");
        assert!(read <= 50, "{sql}: {read} index rows read");
    }
    // Without a limit every row in the bound is read, and only those.
    INDEX_ROWS_READ.with(|n| n.set(0));
    let (_, rows) = rows_of(run(&format!("SELECT count(*) FROM ev WHERE {window}")).unwrap());
    assert_eq!(rows, vec![vec![Value::Int(1999)]]);
    let read = INDEX_ROWS_READ.with(std::cell::Cell::get);
    assert!((1999..=2001).contains(&read), "{read} index rows read");
}

// --- Statistics sweep and checkpoints --------------------

/// Whether `users` has statistics.
fn users_analyzed(engine: &MockEngine) -> bool {
    let id = StorageEngine::lookup_table(engine, "users")
        .unwrap()
        .unwrap()
        .id;
    StorageEngine::table_stats(engine, id).unwrap().is_some()
}

#[test]
fn the_statistics_sweep_starts_nothing_while_a_checkpoint_waits() {
    let engine = seeded_users();
    {
        let mut s = engine.state.lock().unwrap();
        s.sweep.churn = 1_000;
        s.sweep.paused = true;
    }
    let analysed = super::auto_analyze_stale_tables(&engine, 0.1, 50).unwrap();
    assert!(analysed.is_empty());
    assert_eq!(
        engine.scans_of("users"),
        0,
        "no table read while the engine holds back"
    );
    assert!(!users_analyzed(&engine));
    // Once the checkpoint is done the next sweep analyzes the table.
    engine.state.lock().unwrap().sweep.paused = false;
    let analysed = super::auto_analyze_stale_tables(&engine, 0.1, 50).unwrap();
    assert_eq!(analysed, vec!["users".to_owned()]);
    assert!(users_analyzed(&engine));
}

#[test]
fn the_statistics_sweep_gives_way_to_a_checkpoint_a_few_times_then_finishes() {
    let engine = seeded_users();
    {
        let mut s = engine.state.lock().unwrap();
        s.sweep.churn = 1_000;
        s.sweep.pause_on_begin = true;
    }
    let mut state = super::AutoAnalyzeSweep::default();
    for sweep in 1..=super::MAX_TIMES_GIVEN_WAY {
        // A checkpoint comes while the table is read: the read stops and the sweep ends.
        engine.state.lock().unwrap().sweep.paused = false;
        let analysed = super::auto_analyze_stale_tables_in(&engine, 0.1, 50, &mut state).unwrap();
        assert!(analysed.is_empty(), "sweep {sweep} gave way");
        assert!(!users_analyzed(&engine));
        assert_eq!(engine.scans_of("users"), sweep);
    }
    // Without the state carried over, a sweep keeps giving way.
    engine.state.lock().unwrap().sweep.paused = false;
    assert!(
        super::auto_analyze_stale_tables(&engine, 0.1, 50)
            .unwrap()
            .is_empty()
    );
    assert!(!users_analyzed(&engine));
    // With it, the next sweep reads the table to its end even with a checkpoint waiting, so a
    // table too large to read between two checkpoints still gets statistics.
    engine.state.lock().unwrap().sweep.paused = false;
    let analysed = super::auto_analyze_stale_tables_in(&engine, 0.1, 50, &mut state).unwrap();
    assert_eq!(analysed, vec!["users".to_owned()]);
    assert!(users_analyzed(&engine));
    // A user's ANALYZE never gives way.
    engine.state.lock().unwrap().sweep.churn = 0;
    run("ANALYZE users", &engine).unwrap();
}

#[test]
fn the_statistics_sweep_forgets_a_dropped_table_once_it_sees_every_table() {
    let engine = seeded_users();
    {
        let mut s = engine.state.lock().unwrap();
        s.sweep.churn = 1_000;
        s.sweep.pause_on_begin = true;
    }
    let users = StorageEngine::lookup_table(&engine, "users")
        .unwrap()
        .unwrap()
        .id
        .0;
    let mut state = super::AutoAnalyzeSweep::default();
    assert!(
        super::auto_analyze_stale_tables_in(&engine, 0.1, 50, &mut state)
            .unwrap()
            .is_empty()
    );
    assert_eq!(state.given_way.get(&users), Some(&1), "the read gave way");
    {
        let mut s = engine.state.lock().unwrap();
        s.sweep.pause_on_begin = false;
        s.sweep.paused = false;
    }
    run("DROP TABLE users", &engine).unwrap();
    run("CREATE TABLE others (id INT)", &engine).unwrap();
    // A sweep that stops before it has seen every table cannot tell a dropped table from one it
    // did not reach, so it keeps the count.
    engine.state.lock().unwrap().sweep.paused = true;
    assert!(
        super::auto_analyze_stale_tables_in(&engine, 0.1, 50, &mut state)
            .unwrap()
            .is_empty()
    );
    assert_eq!(state.given_way.get(&users), Some(&1));
    // One that sees every table forgets it.
    engine.state.lock().unwrap().sweep.paused = false;
    let analysed = super::auto_analyze_stale_tables_in(&engine, 0.1, 50, &mut state).unwrap();
    assert_eq!(analysed, vec!["others".to_owned()]);
    assert!(state.given_way.is_empty(), "{:?}", state.given_way);
}

#[test]
fn the_statistics_sweep_stores_nothing_for_a_table_gone_while_it_computed() {
    let engine = seeded_users();
    {
        let mut s = engine.state.lock().unwrap();
        s.sweep.churn = 1_000;
        s.sweep.tables_gone_by_id = true;
    }
    let analysed = super::auto_analyze_stale_tables(&engine, 0.1, 50).unwrap();
    assert!(analysed.is_empty());
    assert_eq!(engine.scans_of("users"), 1, "the rows were read");
    assert!(
        !users_analyzed(&engine),
        "but nothing was stored for a table no longer there"
    );
}

// --- How much of a table an upsert and a foreign key check read ------------------------------

/// A session over `engine` that runs one statement at a time, with the rows the whole-table reads
/// decoded while it ran.
fn counted_runner(engine: &dyn StorageEngine) -> impl FnMut(&str) -> (ExecutionResult, usize) + '_ {
    use super::scan::TABLE_ROWS_READ;

    struct Cat<'a>(&'a dyn StorageEngine);
    impl Catalog for Cat<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            self.0.lookup_table(name).map_err(Into::into)
        }
    }
    let mut session = super::Session::new(engine);
    move |sql: &str| {
        let logical = analyze(parse(sql).unwrap(), &Cat(engine)).unwrap();
        TABLE_ROWS_READ.with(|n| n.set(0));
        let result = session
            .execute(plan(logical))
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        (result, TABLE_ROWS_READ.with(std::cell::Cell::get))
    }
}

/// An upsert finds the row each proposed row conflicts with through the arbiter's index, so the
/// rows it reads do not grow with the table: it used to read the whole table once per statement
/// and walk it once per proposed row.
#[test]
fn an_upsert_reads_no_more_of_the_table_as_it_grows() {
    for size in [2_000_i64, 16_000] {
        let engine = nusadb_btree::BtreeEngine::new();
        let mut run = counted_runner(&engine);
        for sql in [
            "CREATE TABLE t (id INT PRIMARY KEY, v INT NOT NULL)".to_owned(),
            "CREATE TABLE c (a INT, b TEXT, v INT, CONSTRAINT c_ba UNIQUE (b, a))".to_owned(),
            "CREATE TABLE w (id INT, k TEXT, v INT)".to_owned(),
            "CREATE UNIQUE INDEX w_k ON w (k)".to_owned(),
            format!("INSERT INTO t SELECT g, 0 FROM generate_series(1, {size}) g"),
            format!("INSERT INTO c SELECT g, 'k' || g, 0 FROM generate_series(1, {size}) g"),
            format!("INSERT INTO w SELECT g, 'k' || g, 0 FROM generate_series(1, {size}) g"),
        ] {
            run(&sql);
        }
        // Ten proposed rows update existing ones, ten insert.
        let from = size - 9;
        let to = size + 10;
        for sql in [
            format!(
                "INSERT INTO t SELECT g, 1 FROM generate_series({from}, {to}) g \
                 ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v"
            ),
            format!(
                "INSERT INTO c SELECT g, 'k' || g, 1 FROM generate_series({from}, {to}) g \
                 ON CONFLICT (a, b) DO UPDATE SET v = EXCLUDED.v"
            ),
            format!(
                "INSERT INTO w SELECT g, 'k' || g, 1 FROM generate_series({from}, {to}) g \
                 ON CONFLICT (k) DO UPDATE SET v = EXCLUDED.v"
            ),
        ] {
            let (result, read) = run(&sql);
            assert_eq!(inserted_count(result), 20, "{sql}");
            assert!(
                read <= 64,
                "table of {size} rows: {read} rows read by {sql}"
            );
        }
    }
}

/// A child row's parent is looked up by key in the parent's index, so writing one child reads
/// nothing of a large parent table: the check used to read the whole parent per foreign key.
#[test]
fn a_child_write_reads_no_more_of_the_parent_as_it_grows() {
    for size in [2_000_i64, 16_000] {
        let engine = nusadb_btree::BtreeEngine::new();
        let mut run = counted_runner(&engine);
        for sql in [
            "CREATE TABLE parent (id INT PRIMARY KEY, lvl INT NOT NULL, UNIQUE (id, lvl))"
                .to_owned(),
            "CREATE TABLE child (id INT PRIMARY KEY, pid INT REFERENCES parent (id), \
             plvl INT, FOREIGN KEY (pid, plvl) REFERENCES parent (id, lvl))"
                .to_owned(),
            "CREATE TABLE node (id INT PRIMARY KEY, up INT REFERENCES node (id))".to_owned(),
            format!("INSERT INTO parent SELECT g, 1 FROM generate_series(1, {size}) g"),
            format!("INSERT INTO node SELECT g, NULL FROM generate_series(1, {size}) g"),
        ] {
            run(&sql);
        }
        for sql in [
            format!("INSERT INTO child VALUES (1, {size}, 1)"),
            format!("UPDATE child SET pid = {}, plvl = 1 WHERE id = 1", size - 1),
            format!("INSERT INTO node VALUES ({}, {size})", size + 1),
            format!(
                "INSERT INTO child VALUES (2, {size}, 1) ON CONFLICT (id) DO UPDATE SET pid = \
                 EXCLUDED.pid"
            ),
        ] {
            let (_, read) = run(&sql);
            assert!(
                read <= 16,
                "parent of {size} rows: {read} rows read by {sql}"
            );
        }
    }
}

/// A parent key no index can answer for (a NUMERIC or float key, or a child column of another kind)
/// is found by one walk of the parent that stops at the last key it needs, rather than a read of
/// every parent row.
#[test]
fn a_child_write_walks_the_parent_only_until_its_keys_are_found() {
    let size = 4_000_i64;
    let engine = nusadb_btree::BtreeEngine::new();
    let mut run = counted_runner(&engine);
    for sql in [
        "CREATE TABLE pn (id NUMERIC PRIMARY KEY)".to_owned(),
        "CREATE TABLE pf (id DOUBLE PRECISION PRIMARY KEY)".to_owned(),
        "CREATE TABLE cn (id INT PRIMARY KEY, pid NUMERIC REFERENCES pn (id))".to_owned(),
        "CREATE TABLE cf (id INT PRIMARY KEY, pid INT REFERENCES pf (id))".to_owned(),
        format!("INSERT INTO pn SELECT g FROM generate_series(1, {size}) g"),
        format!("INSERT INTO pf SELECT g FROM generate_series(1, {size}) g"),
    ] {
        run(&sql);
    }
    for (child, far) in [("cn", "4000.00"), ("cf", "4000")] {
        let near = format!("INSERT INTO {child} VALUES (1, 3)");
        let (_, read) = run(&near);
        assert!(read <= 64, "{read} parent rows read by {near}");
        let both = format!("INSERT INTO {child} VALUES (2, 2), (3, {far})");
        let (_, read) = run(&both);
        assert!(
            read <= usize::try_from(size).unwrap(),
            "{read} parent rows read by {both}"
        );
    }
}
