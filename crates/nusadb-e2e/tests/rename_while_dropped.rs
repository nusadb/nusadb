//! A table rename that meets a drop of the table or of its schema by another transaction fails
//! with a code the client can act on: `40001` while the drop is in flight (the engine does not
//! wait), and never an internal error. Afterwards the table is renamed by nobody.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ROOT, ok, one, open, refused};

#[tokio::test]
async fn a_rename_meeting_a_drop_in_flight_is_a_serialization_failure() {
    let mut db = Db::new().await;
    let mut dropper = open(&db.engine, ROOT).await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA s").await;
    ok(root, "CREATE TABLE s.t (a INT)").await;
    for drop in ["DROP TABLE s.t", "DROP SCHEMA s CASCADE"] {
        ok(&mut dropper, "BEGIN").await;
        ok(&mut dropper, drop).await;
        refused(root, "ALTER TABLE s.t RENAME TO t2", "40001").await;
        ok(&mut dropper, "ROLLBACK").await;
    }
    ok(root, "ALTER TABLE s.t RENAME TO t2").await;
    assert_eq!(one(root, "SELECT count(*) FROM s.t2").await, "0");
}
