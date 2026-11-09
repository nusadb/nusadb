//! An unknown savepoint over the wire: `ROLLBACK TO SAVEPOINT` or `RELEASE SAVEPOINT` of a name
//! the transaction does not hold fails with `3B001` and, like any error in a transaction block,
//! fails the block until it ends.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused};

#[tokio::test]
async fn an_unknown_savepoint_is_3b001_and_fails_the_block() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (v INT)").await;
    for sql in ["ROLLBACK TO SAVEPOINT nope", "RELEASE SAVEPOINT nope"] {
        ok(&mut db.owner, "BEGIN").await;
        ok(&mut db.owner, "INSERT INTO t VALUES (1)").await;
        refused(&mut db.owner, sql, "3B001").await;
        refused(&mut db.owner, "SELECT 1", "25P02").await;
        ok(&mut db.owner, "COMMIT").await;
        assert_eq!(one(&mut db.owner, "SELECT count(*) FROM t").await, "0");
    }
    // In a block already failed, rolling back to an unknown savepoint is 3B001 too, and the block
    // stays failed; a known savepoint still recovers it.
    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "SAVEPOINT s").await;
    refused(&mut db.owner, "SELECT 1 / 0", "22012").await;
    refused(&mut db.owner, "ROLLBACK TO SAVEPOINT nope", "3B001").await;
    refused(&mut db.owner, "SELECT 1", "25P02").await;
    ok(&mut db.owner, "ROLLBACK TO SAVEPOINT s").await;
    ok(&mut db.owner, "INSERT INTO t VALUES (2)").await;
    ok(&mut db.owner, "COMMIT").await;
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM t").await, "1");
}
