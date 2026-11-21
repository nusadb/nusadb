//! A drop under a snapshot older than another transaction's drop of the same relation: the
//! statement read the relation at its snapshot, and by the time it holds the lock that relation is
//! gone. It is refused as a serialization failure (`40001`), to be run again, rather than going on
//! to drop what is no longer there.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused, session};

#[tokio::test]
async fn a_drop_whose_relation_another_transaction_dropped_is_refused() {
    let mut db = Db::new().await;
    let mut other = session(&db, wire_session::ROOT).await;
    for (create, drop) in [
        ("CREATE TABLE t (a INT)", "DROP TABLE t"),
        (
            "CREATE MATERIALIZED VIEW t AS SELECT 1 AS a",
            "DROP MATERIALIZED VIEW t",
        ),
    ] {
        ok(&mut db.root, create).await;
        ok(&mut db.root, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
        // The transaction's snapshot is taken here, before the other session's drop commits.
        assert_eq!(one(&mut db.root, "SELECT 1").await, "1");
        ok(&mut other, drop).await;
        ok(&mut other, "CREATE TABLE t (b INT)").await;
        refused(&mut db.root, drop, "40001").await;
        ok(&mut db.root, "ROLLBACK").await;
        // The table the other session made is untouched, and a new statement drops it.
        assert_eq!(
            one(
                &mut db.root,
                "SELECT count(*) FROM information_schema.columns \
                 WHERE table_name = 't' AND column_name = 'b'"
            )
            .await,
            "1"
        );
        ok(&mut db.root, "DROP TABLE t").await;
    }
}
