//! A rename does not hand the renamed object an owner row left under its new name by an object
//! that is gone.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_sql::ast::ObjectKind;
use nusadb_sql::rbac;
use wire_session::{DENIED, Db, ok, one, refused};

/// Run `work` in a transaction of its own on the engine and commit it.
fn in_txn(db: &Db, work: impl FnOnce(&dyn nusadb_core::StorageEngine, nusadb_core::TxnId)) {
    let engine = &*db.engine;
    let txn = engine
        .begin(nusadb_core::engine::IsolationLevel::default())
        .unwrap();
    work(engine, txn);
    engine.commit(txn).unwrap();
}

#[tokio::test]
async fn a_renamed_object_without_an_owner_row_does_not_take_a_stale_one() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE TABLE t (id INT)").await;
    ok(&mut db.root, "INSERT INTO t VALUES (1)").await;
    let key = one(
        &mut db.root,
        "SELECT object FROM nusadb_owners WHERE object IN ('t', 'public.t')",
    )
    .await;
    let stale = key.replace('t', "stale");
    in_txn(&db, |engine, txn| {
        // The table as an earlier release left it, with no owner row, and a row alice's table
        // of the new name left when it went.
        rbac::clear_owner(engine, txn, ObjectKind::Table, &key).unwrap();
        rbac::set_owner(engine, txn, ObjectKind::Table, &stale, "alice").unwrap();
    });
    ok(&mut db.root, "ALTER TABLE t RENAME TO stale").await;
    // The renamed table is still the superuser's alone.
    refused(&mut db.alice, "SELECT id FROM stale", DENIED).await;
    refused(&mut db.alice, "DROP TABLE stale", DENIED).await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_owners WHERE owner = 'alice'"
        )
        .await,
        "0"
    );
    // A renamed object that has an owner row keeps its owner under the new name.
    ok(&mut db.root, "CREATE TABLE u (id INT)").await;
    ok(&mut db.root, "ALTER TABLE u OWNER TO alice").await;
    in_txn(&db, |engine, txn| {
        rbac::set_owner(
            engine,
            txn,
            ObjectKind::Table,
            &key.replace('t', "w"),
            "owner",
        )
        .unwrap();
    });
    ok(&mut db.root, "ALTER TABLE u RENAME TO w").await;
    ok(&mut db.alice, "SELECT id FROM w").await;
    refused(&mut db.owner, "SELECT id FROM w", DENIED).await;
}
