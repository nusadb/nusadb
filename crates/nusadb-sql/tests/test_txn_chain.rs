//! `COMMIT AND CHAIN` and `ROLLBACK AND CHAIN` in an embedded session: the transaction ends and a
//! new one begins at once with its isolation level and access mode.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::{Catalog, Error, ExecutionResult, IndexInfo, Session, analyze, parse, plan};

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
    let logical = analyze(parse(sql).unwrap(), &Cat(engine))?;
    session.execute(plan(logical))
}

fn count(engine: &dyn StorageEngine, session: &mut Session) -> usize {
    match run(engine, session, "SELECT k FROM t").unwrap() {
        ExecutionResult::Rows { rows, .. } => rows.len(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn and_chain_begins_the_next_transaction_at_once() {
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut s = Session::new(engine);
    run(engine, &mut s, "CREATE TABLE t (k INT)").unwrap();

    run(engine, &mut s, "BEGIN").unwrap();
    run(engine, &mut s, "INSERT INTO t VALUES (1)").unwrap();
    run(engine, &mut s, "COMMIT AND CHAIN").unwrap();
    // The chained transaction is open: its insert goes with its rollback.
    run(engine, &mut s, "INSERT INTO t VALUES (2)").unwrap();
    run(engine, &mut s, "ROLLBACK AND CHAIN").unwrap();
    run(engine, &mut s, "INSERT INTO t VALUES (3)").unwrap();
    run(engine, &mut s, "COMMIT AND NO CHAIN").unwrap();
    assert_eq!(count(engine, &mut s), 2);
    // No transaction is open after the plain form.
    let e = run(engine, &mut s, "ROLLBACK").unwrap_err();
    assert_eq!(e.code(), "25P01", "{e}");

    // The access mode carries over.
    run(engine, &mut s, "BEGIN READ ONLY").unwrap();
    run(engine, &mut s, "COMMIT AND CHAIN").unwrap();
    let e = run(engine, &mut s, "INSERT INTO t VALUES (4)").unwrap_err();
    assert_eq!(e.code(), "25006", "{e}");
    run(engine, &mut s, "ROLLBACK").unwrap();

    // Outside a transaction there is nothing to chain from.
    for sql in ["COMMIT AND CHAIN", "ROLLBACK AND CHAIN"] {
        let e = run(engine, &mut s, sql).unwrap_err();
        assert_eq!(e.code(), "25P01", "{sql}: {e}");
    }
    run(engine, &mut s, "INSERT INTO t VALUES (5)").unwrap();
    assert_eq!(count(engine, &mut s), 3);
}
