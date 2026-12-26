//! An application running statements on an engine without the server analyzes them with the
//! server's own catalog adapter, `nusadb_wire::EngineCatalog`: a query on a partitioned table reads
//! its partitions, and an inheritance parent reads its children, as over a connection.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use std::collections::HashMap;

use nusadb_btree::BtreeEngine;
use nusadb_core::{IsolationLevel, StorageEngine};
use nusadb_sql::{Error, ExecutionResult, analyze, execute_in_txn_as, parse, plan};
use nusadb_wire::EngineCatalog;

const ROOT: &str = "nusadb-root";

/// Run `sql` in a transaction of its own, analyzed with the server's catalog adapter.
fn run(engine: &BtreeEngine, sql: &str) -> Result<ExecutionResult, Error> {
    let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
    let result = (|| {
        let logical = analyze(
            parse(sql)?,
            &EngineCatalog::new(engine, txn, ROOT, &HashMap::new()),
        )?;
        execute_in_txn_as(plan(logical), engine, txn, ROOT)
    })();
    match &result {
        Ok(_) => engine.commit(txn).unwrap(),
        Err(_) => engine.rollback(txn).unwrap(),
    }
    result
}

fn count(result: ExecutionResult) -> i64 {
    let ExecutionResult::Rows { rows, .. } = result else {
        panic!("expected rows");
    };
    match rows.first().and_then(|r| r.first()) {
        Some(nusadb_sql::ast::Value::Int(n)) => *n,
        other => panic!("expected a count, got {other:?}"),
    }
}

#[test]
fn the_server_catalog_reads_partitions_and_children() {
    let engine = BtreeEngine::new();
    for sql in [
        "CREATE TABLE m (id INT, v TEXT) PARTITION BY RANGE (id)",
        "CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (100)",
        "CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (100) TO (200)",
        "INSERT INTO m SELECT g, 'x' FROM generate_series(0, 199) AS s(g)",
        "CREATE TABLE plain (a INT)",
        "INSERT INTO plain VALUES (1), (2)",
    ] {
        run(&engine, sql).unwrap_or_else(|e| panic!("`{sql}`: {e}"));
    }
    assert_eq!(count(run(&engine, "SELECT count(*) FROM m").unwrap()), 200);
    assert_eq!(
        count(run(&engine, "SELECT count(*) FROM m2 WHERE id >= 150").unwrap()),
        50
    );

    // An inheritance parent reads its own rows and its child's, and a DELETE through it reaches
    // the child.
    for sql in [
        "CREATE TABLE base (a INT)",
        "CREATE TABLE kid (b INT) INHERITS (base)",
        "INSERT INTO base VALUES (1)",
        "INSERT INTO kid VALUES (2, 20), (3, 30)",
        "DELETE FROM base WHERE a = 3",
    ] {
        run(&engine, sql).unwrap_or_else(|e| panic!("`{sql}`: {e}"));
    }
    assert_eq!(count(run(&engine, "SELECT count(*) FROM base").unwrap()), 2);
    assert_eq!(count(run(&engine, "SELECT count(*) FROM kid").unwrap()), 1);
}
