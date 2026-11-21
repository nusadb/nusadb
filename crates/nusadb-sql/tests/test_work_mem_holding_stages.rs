//! The stages that hold every row of an input and cannot spill it (the set of an `IN`, `ANY` or
//! `ALL` subquery, the inner side of a nested-loop or lateral join), and the aggregates whose
//! result is everything they collect (`array_agg`, `json_agg`, `string_agg`, `json_object_agg`,
//! the ordered-set aggregates), answer to the work memory: past it they are refused with `53200`.
//! A subquery that needs one row (`EXISTS`, a scalar subquery) holds no more than that.
//!
//! `work_mem` is process-wide, so this lives in its own test binary, runs its cases in one test,
//! and resets it before returning.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::ast::Value;
use nusadb_sql::{
    Catalog, Error, ExecutionResult, IndexInfo, Session, analyze, parse, plan, set_work_mem,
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

#[test]
fn stages_that_hold_their_input_answer_to_the_work_memory() {
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);
    run(
        engine,
        &mut session,
        "CREATE TABLE src (id INT, b BYTEA, t TEXT, n INT)",
    )
    .unwrap();
    // 200 rows of 3 KB values: about 600 KB, far past a 64 KiB work memory.
    run(
        engine,
        &mut session,
        "INSERT INTO src SELECT i, convert_to(repeat('x', 3000) || i, 'UTF8'), \
         repeat('y', 3000) || i, i FROM generate_series(1, 200) AS i",
    )
    .unwrap();
    set_work_mem(64 << 10);
    // A session of its own: a session answers a query it ran before from its cache.
    let mut session = Session::new(engine);
    for sql in [
        "SELECT count(*) FROM src WHERE b IN (SELECT b FROM src)",
        "SELECT count(*) FROM src WHERE b NOT IN (SELECT b FROM src WHERE id > 1)",
        "SELECT count(*) FROM src WHERE t < ANY (SELECT t FROM src)",
        "SELECT count(*) FROM src a JOIN src c ON a.t < c.t",
        "SELECT count(*) FROM src a, LATERAL (SELECT b FROM src c WHERE c.id >= a.id) l",
        "SELECT length(array_agg(t)::text) FROM src",
        "SELECT length(json_agg(t)::text) FROM src",
        "SELECT length(string_agg(t, ',')) FROM src",
        "SELECT length(string_agg(t, ',' ORDER BY id)) FROM src",
        "SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY t) FROM src",
    ] {
        let err = run(engine, &mut session, sql).expect_err(sql);
        assert_eq!(err.sqlstate(), "53200", "{sql}: {err}");
    }
    // A subquery that needs one row holds no more than that.
    for (sql, want) in [
        ("SELECT EXISTS (SELECT b FROM src)", Value::Bool(true)),
        (
            "SELECT NOT EXISTS (SELECT b FROM src WHERE id > 0)",
            Value::Bool(false),
        ),
        (
            "SELECT octet_length((SELECT b FROM src WHERE id = 7))",
            Value::Int(3001),
        ),
    ] {
        let Ok(ExecutionResult::Rows { rows, .. }) = run(engine, &mut session, sql) else {
            panic!("{sql} was not answered");
        };
        assert_eq!(rows, vec![vec![want]], "{sql}");
    }
    // A scalar subquery still refuses a second row.
    assert!(run(engine, &mut session, "SELECT (SELECT b FROM src)").is_err());
    set_work_mem(0);
}
