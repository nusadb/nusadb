//! External merge sort: `ORDER BY` with spill-to-disk enabled must return rows in exactly
//! the same order as the in-memory sort, whether the input fits the budget or overflows it into
//! many runs that are k-way merged. Each ORDER BY ends in a unique tiebreaker (`id`), so the order
//! is total and the comparison is exact-sequence (stronger than a multiset).
//!
//! `spill_config` is a process-wide static, so this lives in its own test binary, each test holds
//! [`SPILL_CONFIG`] while it sets the config (the test harness runs tests in parallel), and each
//! resets the config to `None` before returning.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::{
    Catalog, Error, ExecutionResult, IndexInfo, Row, RowSink, Session, SpillConfig, analyze, parse,
    plan, set_spill_config,
};

/// Held by each test for as long as it sets the process-wide spill config, so two tests never set
/// it under one another.
static SPILL_CONFIG: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Collects the rows a streamed statement passes on, in order.
#[derive(Default)]
struct Collect(Vec<Row>);
impl RowSink for Collect {
    fn columns(&mut self, _columns: &[String]) -> Result<(), Error> {
        Ok(())
    }
    fn row(&mut self, row: &[nusadb_sql::ast::Value]) -> Result<(), Error> {
        self.0.push(row.to_vec());
        Ok(())
    }
}

/// The rows of `sql` through the streamed path, which spills, in the order it passes them on.
fn streamed(engine: &dyn StorageEngine, sql: &str) -> Result<Vec<Row>, Error> {
    let mut sink = Collect::default();
    let logical = analyze(parse(sql)?, &Cat(engine))?;
    Session::new(engine).execute_streaming(plan(logical), &mut sink)?;
    Ok(sink.0)
}

struct Cat<'a>(&'a dyn StorageEngine);
impl Catalog for Cat<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        self.0.lookup_table(name).map_err(Into::into)
    }
    fn list_indexes(&self, _: &str) -> Result<Vec<IndexInfo>, Error> {
        Ok(Vec::new())
    }
}

fn exec(engine: &dyn StorageEngine, session: &mut Session, sql: &str) -> ExecutionResult {
    let logical = analyze(parse(sql).unwrap(), &Cat(engine)).unwrap();
    session.execute(plan(logical)).unwrap()
}

/// Rows in the order the query returned them (no re-sorting — the order is the thing under test).
fn ordered(engine: &dyn StorageEngine, session: &mut Session, sql: &str) -> Vec<Row> {
    let ExecutionResult::Rows { rows, .. } = exec(engine, session, sql) else {
        panic!("expected rows from: {sql}");
    };
    rows
}

#[test]
fn external_sort_matches_in_memory_then_resets() {
    // Poisoned only by a test that failed holding it; each test sets the config it needs first.
    let _config = SPILL_CONFIG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);

    exec(
        engine,
        &mut session,
        "CREATE TABLE t (id INT NOT NULL, grp INT, name TEXT)",
    );
    // 100 rows: `grp` has ties and NULLs (every 7th), so multi-key orders exercise the tiebreaker
    // and NULL placement; `name` widens each row so a 64-byte budget forces many runs.
    for i in 0..100 {
        let grp = if i % 7 == 0 {
            "NULL".to_owned()
        } else {
            ((i * 31) % 17).to_string()
        };
        exec(
            engine,
            &mut session,
            &format!("INSERT INTO t VALUES ({i}, {grp}, 'row-{i}-padding')"),
        );
    }

    let dir = std::env::temp_dir();
    for order in [
        "ORDER BY id",
        "ORDER BY id DESC",
        "ORDER BY grp, id",
        "ORDER BY grp DESC NULLS FIRST, id",
    ] {
        let sql = format!("SELECT id, grp FROM t {order}");

        set_spill_config(None);
        let baseline = ordered(engine, &mut session, &sql);
        assert_eq!(baseline.len(), 100, "{order}: all rows returned");

        // Build fits a generous budget → in-memory sort fast path.
        set_spill_config(Some(SpillConfig {
            dir: dir.clone(),
            threshold_bytes: 8 * 1024 * 1024,
        }));
        assert_eq!(
            ordered(engine, &mut session, &sql),
            baseline,
            "{order}: external sort (fits budget) must match in-memory order"
        );

        // Tiny budget → many sorted runs spilled to disk and k-way merged.
        set_spill_config(Some(SpillConfig {
            dir: dir.clone(),
            threshold_bytes: 64,
        }));
        assert_eq!(
            ordered(engine, &mut session, &sql),
            baseline,
            "{order}: external sort (k-way merge of disk runs) must match in-memory order"
        );
    }

    set_spill_config(None);
}

/// A sort that cuts thousands of runs merges them a level at a time, a bounded number at once, and
/// still returns every row in order, rows of equal keys in the order they were read.
#[test]
fn a_sort_of_thousands_of_runs_merges_them_in_levels() {
    // Poisoned only by a test that failed holding it; each test sets the config it needs first.
    let _config = SPILL_CONFIG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);
    exec(engine, &mut session, "CREATE TABLE big (id INT, grp INT)");
    exec(
        engine,
        &mut session,
        "INSERT INTO big SELECT g, (g * 7919) % 13 FROM generate_series(1, 6000) AS g",
    );
    let sql = "SELECT id, grp FROM big ORDER BY grp";
    set_spill_config(None);
    let baseline = ordered(engine, &mut session, sql);
    assert_eq!(baseline.len(), 6000);
    // About one row a run: six thousand runs, more than the square of what one merge takes.
    let dir = std::env::temp_dir().join(format!("nusadb-sort-levels-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    set_spill_config(Some(SpillConfig {
        dir: dir.clone(),
        threshold_bytes: 64,
    }));
    let spilled = streamed(engine, sql).unwrap();
    // The rows go to disk: with nowhere to put them the sort fails.
    set_spill_config(Some(SpillConfig {
        dir: dir.join("missing"),
        threshold_bytes: 64,
    }));
    assert!(streamed(engine, sql).is_err());
    set_spill_config(None);
    assert_eq!(spilled, baseline);
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "runs left on disk"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
