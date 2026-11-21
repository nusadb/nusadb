//! Stages that hold rows past the work memory spill instead of growing: a DISTINCT aggregate's
//! values, a recursive CTE's result, a CTE computed once. Each answers exactly what the in-memory
//! path answers, leaves no spill file behind, and without spill-to-disk a stage past `work_mem` is
//! refused with `53200`.
//!
//! `spill_config` and `work_mem` are process-wide, so this lives in its own test binary, runs its
//! cases in one test, and resets both before returning.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::{
    Catalog, Error, ExecutionResult, IndexInfo, Row, Session, SpillConfig, analyze, parse, plan,
    set_spill_config, set_work_mem,
};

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

fn run(
    engine: &dyn StorageEngine,
    session: &mut Session,
    sql: &str,
) -> Result<ExecutionResult, Error> {
    let logical = analyze(parse(sql)?, &Cat(engine))?;
    session.execute(plan(logical))
}

fn rows(engine: &dyn StorageEngine, session: &mut Session, sql: &str) -> Vec<Row> {
    let ExecutionResult::Rows { mut rows, .. } = run(engine, session, sql).unwrap() else {
        panic!("expected rows from: {sql}");
    };
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

/// The spill files in `dir`.
fn spill_files(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("nusadb-spill-"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn stages_past_the_work_memory_spill_and_answer_as_in_memory() {
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);
    run(
        engine,
        &mut session,
        "CREATE TABLE t (g INT, v INT, s TEXT)",
    )
    .unwrap();
    run(
        engine,
        &mut session,
        "INSERT INTO t SELECT x % 7, x % 3001, 'w' || (x % 997) FROM generate_series(1, 20000) AS x",
    )
    .unwrap();
    let queries = [
        // DISTINCT aggregates: scalar, grouped, several at once, with plain aggregates beside them.
        "SELECT count(DISTINCT v), sum(DISTINCT v), avg(DISTINCT v), min(DISTINCT s), \
         max(DISTINCT s), count(*) FROM t",
        "SELECT g, count(DISTINCT v), count(DISTINCT s), sum(v) FROM t GROUP BY g",
        // A recursive CTE whose result outgrows the budget.
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 30000) \
         SELECT count(*), sum(n), max(n) FROM r",
        // A CTE computed once (read twice), and one marked MATERIALIZED, past the budget.
        "WITH c AS (SELECT g, v FROM t) SELECT count(*), (SELECT sum(v) FROM c) FROM c WHERE g = 3",
        "WITH c AS MATERIALIZED (SELECT v, s FROM t) SELECT count(*), min(s), max(v) FROM c",
        // STRING_AGG built as it goes.
        "SELECT length(string_agg(s, ',')), count(*) FROM t",
    ];
    // The in-memory answers first.
    let expected: Vec<Vec<Row>> = queries
        .iter()
        .map(|q| rows(engine, &mut session, q))
        .collect();

    let dir = std::env::temp_dir().join(format!("nusadb-bound-rows-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    set_spill_config(Some(SpillConfig {
        dir: dir.clone(),
        threshold_bytes: 4096,
    }));
    // A session of its own per pass: a session answers a query it ran before from its cache.
    let mut session = Session::new(engine);
    for (query, want) in queries.iter().zip(&expected) {
        assert_eq!(&rows(engine, &mut session, query), want, "{query}");
        assert!(
            spill_files(&dir).is_empty(),
            "spill files left after {query}"
        );
    }
    // Each of them does go to disk: with a spill directory that does not exist, every one fails.
    set_spill_config(Some(SpillConfig {
        dir: dir.join("missing"),
        threshold_bytes: 4096,
    }));
    let mut session = Session::new(engine);
    for query in queries.iter().filter(|q| !q.contains("string_agg")) {
        assert!(
            run(engine, &mut session, query).is_err(),
            "{query} did not spill"
        );
    }
    set_spill_config(None);

    // Without spill-to-disk, a stage past work_mem is refused as a resource limit, not an internal
    // error.
    set_work_mem(4096);
    let mut session = Session::new(engine);
    let err = run(
        engine,
        &mut session,
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 30000) \
         SELECT count(*) FROM r",
    )
    .unwrap_err();
    assert_eq!(err.sqlstate(), "53200", "{err}");
    set_work_mem(0);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An integer series streams one row at a time, so it has no row limit of its own.
#[test]
fn a_streamed_series_has_no_row_limit() {
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);
    assert_eq!(
        rows(
            engine,
            &mut session,
            "SELECT count(*), max(g) FROM generate_series(1, 10000001) AS g"
        ),
        vec![vec![
            nusadb_sql::ast::Value::Int(10_000_001),
            nusadb_sql::ast::Value::Int(10_000_001)
        ]]
    );
}
