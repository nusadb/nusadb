//! `VACUUM FULL` gives back the disk space of dead pages: after it, the next two checkpoints
//! leave the database's page segments holding its live pages only.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic"
)]

use std::path::Path;

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::{Catalog, ExecutionResult, IndexInfo, Session, analyze, parse, plan};

struct Cat<'a>(&'a dyn StorageEngine);
impl Catalog for Cat<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.0.lookup_table(name).map_err(Into::into)
    }
    fn list_indexes(&self, _: &str) -> Result<Vec<IndexInfo>, nusadb_sql::Error> {
        Ok(Vec::new())
    }
}

fn exec(engine: &BtreeEngine, session: &mut Session, sql: &str) -> ExecutionResult {
    let logical = analyze(parse(sql).unwrap(), &Cat(engine))
        .unwrap_or_else(|e| panic!("`{sql}` should analyze: {e}"));
    session
        .execute(plan(logical))
        .unwrap_or_else(|e| panic!("`{sql}` should succeed: {e}"))
}

/// Bytes of the page segments beside the log at `wal`.
fn segment_bytes(wal: &Path) -> u64 {
    std::fs::read_dir(format!("{}.pages", wal.display()))
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum()
}

#[test]
fn vacuum_full_gives_back_the_space_of_a_dropped_table() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let engine = BtreeEngine::open(&wal).unwrap();
    let mut session = Session::new(&engine);
    // Both tables land in one segment, so the dropped one leaves dead pages in a segment the
    // image still names.
    exec(
        &engine,
        &mut session,
        "CREATE TABLE kept (id INT, pad TEXT)",
    );
    exec(
        &engine,
        &mut session,
        "CREATE TABLE gone (id INT, pad TEXT)",
    );
    exec(
        &engine,
        &mut session,
        "INSERT INTO kept SELECT g, repeat('k', 200) FROM generate_series(1, 5000) AS s(g)",
    );
    exec(
        &engine,
        &mut session,
        "INSERT INTO gone SELECT g, repeat('g', 200) FROM generate_series(1, 30000) AS s(g)",
    );
    drop(session);
    engine.checkpoint().unwrap();
    let mut session = Session::new(&engine);
    exec(&engine, &mut session, "DROP TABLE gone");
    exec(&engine, &mut session, "VACUUM");
    drop(session);
    engine.checkpoint().unwrap();
    engine.checkpoint().unwrap();
    let before = segment_bytes(&wal);

    let mut session = Session::new(&engine);
    exec(&engine, &mut session, "VACUUM FULL");
    drop(session);
    engine.checkpoint().unwrap();
    engine.checkpoint().unwrap();
    let after = segment_bytes(&wal);
    assert!(
        after * 3 < before,
        "VACUUM FULL and two checkpoints left {after} bytes of segments, {before} before"
    );

    let mut session = Session::new(&engine);
    let ExecutionResult::Rows { rows, .. } =
        exec(&engine, &mut session, "SELECT count(*) FROM kept")
    else {
        panic!("expected rows");
    };
    assert_eq!(rows[0][0], nusadb_sql::ast::Value::Int(5000));
}
