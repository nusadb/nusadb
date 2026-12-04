//! As a database opens, the record of the functions stored definitions call is brought in line with
//! the definitions: what an earlier release made without recording is recorded, a definition it
//! changed is recorded again, and what it dropped is forgotten.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use wire_session::{Db, ok, refused};

const CATALOG: &str = "nusadb_dependencies";

/// Every row of the record, as its columns joined by `|`, sorted.
async fn record(conn: &mut wire_session::Conn) -> Vec<String> {
    let mut rows: Vec<String> = ok(conn, &format!("SELECT * FROM {CATALOG}"))
        .await
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(Option::unwrap_or_default)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    rows.sort();
    rows
}

/// What an earlier release leaves: definitions with no record of what they call.
fn forget_the_record(engine: &dyn StorageEngine) {
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    let table = engine.lookup_table_as_of(txn, CATALOG).unwrap().unwrap();
    let mut doomed = Vec::new();
    let mut scan = engine.scan(txn, table.id).unwrap();
    while let Some((tid, _)) = scan.try_next().unwrap() {
        doomed.push(tid);
    }
    drop(scan);
    for tid in doomed {
        engine.delete(txn, table.id, tid).unwrap();
    }
    engine.commit(txn).unwrap();
}

#[tokio::test]
async fn opening_records_what_an_earlier_release_left_unrecorded() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA sq",
        "CREATE FUNCTION f(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE FUNCTION sq.g(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN RETURN NEW; END $$",
        "CREATE TABLE t (v INT CHECK (f(v) > 0), d INT DEFAULT f(1))",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON t USING ((E'\\'' = '\"') OR sq.g(v) > 0)",
        "CREATE TRIGGER tg BEFORE INSERT ON t FOR EACH ROW WHEN (f(NEW.v) > 0) \
         EXECUTE FUNCTION tf()",
        "CREATE VIEW v AS SELECT f(1) AS x",
        "CREATE MATERIALIZED VIEW mv AS SELECT sq.g(1) AS x",
        "CREATE DOMAIN dom AS INT CHECK (f(VALUE) > 0)",
        "CREATE FUNCTION tfi() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN RETURN NEW; END $$",
        "CREATE VIEW vw AS SELECT v FROM t",
        "CREATE TRIGGER vwi INSTEAD OF INSERT ON vw FOR EACH ROW EXECUTE FUNCTION tfi()",
    ] {
        ok(root, sql).await;
    }
    let made = record(root).await;
    assert_eq!(made.len(), 9, "{made:?}");
    // What an earlier release leaves holds nothing until the database opens again.
    forget_the_record(&*db.engine);
    ok(root, "BEGIN").await;
    ok(root, "DROP FUNCTION tf").await;
    ok(root, "ROLLBACK").await;
    let synced = nusadb_sql::sync_routine_dependencies(&*db.engine).unwrap();
    assert_eq!(synced.recorded, 8, "{synced:?}");
    assert!(synced.unanalyzed.is_empty(), "{synced:?}");
    assert_eq!(record(root).await, made);
    for function in ["f", "sq.g", "tf", "tfi"] {
        refused(root, &format!("DROP FUNCTION {function}"), "2BP01").await;
    }
    // Opening again finds the record in line and changes nothing.
    let again = nusadb_sql::sync_routine_dependencies(&*db.engine).unwrap();
    assert_eq!(again.recorded, 0, "{again:?}");
    assert_eq!(record(root).await, made);
}

#[tokio::test]
async fn opening_forgets_what_an_earlier_release_dropped_and_rereads_what_it_changed() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE FUNCTION f(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE FUNCTION g(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE VIEW v AS SELECT f(1) AS x",
        "CREATE VIEW w AS SELECT g(1) AS x",
    ] {
        ok(root, sql).await;
    }
    let made = ok(root, &format!("SELECT * FROM {CATALOG}")).await;
    assert_eq!(made.len(), 2, "{made:?}");
    // An earlier release replaces `v` to call `g` and drops `w`, recording neither: the record
    // still says what it said before.
    ok(root, "CREATE OR REPLACE VIEW v AS SELECT g(1) AS x").await;
    ok(root, "DROP VIEW w").await;
    forget_the_record(&*db.engine);
    for row in &made {
        let values: Vec<String> = row
            .iter()
            .map(|cell| format!("'{}'", cell.clone().unwrap_or_default().replace('\'', "''")))
            .collect();
        ok(
            root,
            &format!("INSERT INTO {CATALOG} VALUES ({})", values.join(", ")),
        )
        .await;
    }
    // As the record stands, `f` is held and `g` is not.
    refused(root, "DROP FUNCTION f", "2BP01").await;
    let synced = nusadb_sql::sync_routine_dependencies(&*db.engine).unwrap();
    assert_eq!((synced.recorded, synced.forgotten), (1, 1), "{synced:?}");
    ok(root, "BEGIN").await;
    ok(root, "DROP FUNCTION f").await;
    ok(root, "ROLLBACK").await;
    refused(root, "DROP FUNCTION g", "2BP01").await;
}

#[tokio::test]
async fn after_a_reopen_a_materialized_view_and_a_when_call_what_their_creation_found() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&path).unwrap());
        let mut root = wire_session::open(&engine, wire_session::ROOT).await;
        for sql in [
            "CREATE SCHEMA app",
            "CREATE FUNCTION app.a3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "CREATE TABLE tw (v INT)",
            "CREATE FUNCTION skip() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN RETURN NULL; END $$",
            "SET search_path = app, public",
            "CREATE MATERIALIZED VIEW mva AS SELECT a3(6) AS x",
            "CREATE TRIGGER tg BEFORE INSERT ON tw FOR EACH ROW WHEN (a3(NEW.v) < 0) \
             EXECUTE FUNCTION skip()",
        ] {
            ok(&mut root, sql).await;
        }
        drop(root);
        for _ in 0..1000 {
            if Arc::strong_count(&engine) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(Arc::strong_count(&engine), 1, "the session did not end");
    }
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&path).unwrap());
    let synced = nusadb_sql::sync_routine_dependencies(&*engine).unwrap();
    assert_eq!(
        (synced.recorded, synced.unanalyzed.len()),
        (0, 0),
        "{synced:?}"
    );
    let mut root = wire_session::open(&engine, wire_session::ROOT).await;
    // A function of the name in the default schema, which a reset search path finds.
    for sql in [
        "CREATE FUNCTION public.a3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT -777'",
        "REFRESH MATERIALIZED VIEW mva",
        "INSERT INTO tw VALUES (1)",
        "INSERT INTO tw VALUES (-1)",
    ] {
        ok(&mut root, sql).await;
    }
    assert_eq!(
        ok(&mut root, "SELECT x FROM mva").await,
        [[Some("6".to_owned())]]
    );
    assert_eq!(
        ok(&mut root, "SELECT v FROM tw").await,
        [[Some("1".to_owned())]]
    );
    refused(&mut root, "DROP FUNCTION app.a3", "2BP01").await;
}
