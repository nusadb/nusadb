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
    // A definition with no record holds nothing until the database opens again.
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
    // The rows of the dropped view are gone, and `v` is recorded calling `g` alone.
    assert_eq!(
        ok(
            root,
            &format!("SELECT name, routine_name FROM {CATALOG} ORDER BY name, routine_name")
        )
        .await,
        [[Some("v".to_owned()), Some("g".to_owned())]]
    );
    ok(root, "BEGIN").await;
    ok(root, "DROP FUNCTION f").await;
    ok(root, "ROLLBACK").await;
    refused(root, "DROP FUNCTION g", "2BP01").await;
}

/// What a definition is recorded as calling, as `routine_kind|routine_schema|routine_name` rows
/// sorted.
async fn calls_of(conn: &mut wire_session::Conn, name: &str) -> Vec<String> {
    let mut rows: Vec<String> = ok(
        conn,
        &format!(
            "SELECT routine_kind, routine_schema, routine_name FROM {CATALOG} \
             WHERE name = '{name}'"
        ),
    )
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

#[tokio::test]
async fn a_when_naming_a_missing_function_keeps_working_and_is_recorded_once_the_function_exists() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN RETURN NEW; END $$",
        "CREATE FUNCTION wlate(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE FUNCTION gate2(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT 0'",
        "CREATE FUNCTION hw2(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE TABLE tl (v INT)",
        "CREATE TABLE t2 (v INT)",
        "CREATE TRIGGER tgl BEFORE INSERT ON tl FOR EACH ROW WHEN (wlate(NEW.v) > 0) \
         EXECUTE FUNCTION tf()",
        "CREATE TRIGGER tg2 BEFORE INSERT ON t2 FOR EACH ROW \
         WHEN (gate2(NEW.v) > 0 OR hw2(NEW.v) > 0) EXECUTE FUNCTION tf()",
    ] {
        ok(root, sql).await;
    }
    // A database with no record whose triggers name functions that do not exist.
    forget_the_record(&*db.engine);
    ok(root, "DROP FUNCTION wlate").await;
    ok(root, "DROP FUNCTION gate2").await;
    let synced = nusadb_sql::sync_routine_dependencies(&*db.engine).unwrap();
    let mut unanalyzed: Vec<&str> = synced
        .unanalyzed
        .iter()
        .map(|(definition, _)| definition.as_str())
        .collect();
    unanalyzed.sort_unstable();
    assert_eq!(
        unanalyzed,
        ["trigger tg2 on table t2", "trigger tgl on table tl"],
        "{synced:?}"
    );
    // What analyzes is recorded, and the trigger is marked.
    assert_eq!(
        calls_of(root, "tgl").await,
        ["function|public|tf", "unresolved||"]
    );
    assert_eq!(
        calls_of(root, "tg2").await,
        ["function|public|tf", "unresolved||"]
    );
    // Each is reported once: opening again lists none and changes nothing.
    let again = nusadb_sql::sync_routine_dependencies(&*db.engine).unwrap();
    assert!(again.unanalyzed.is_empty(), "{again:?}");
    assert_eq!(again.recorded, 0, "{again:?}");
    // The triggers fire as they did: their condition fails while the function is missing, and
    // their tables can still be altered.
    refused(root, "INSERT INTO tl VALUES (1)", "42883").await;
    refused(root, "INSERT INTO t2 VALUES (1)", "42883").await;
    ok(root, "ALTER TABLE tl ADD COLUMN w INT").await;
    // A function a condition names is recorded as it is created, and held from then on.
    ok(
        root,
        "CREATE FUNCTION wlate(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
    )
    .await;
    assert_eq!(
        calls_of(root, "tgl").await,
        ["function|public|tf", "function|public|wlate"]
    );
    refused(root, "DROP FUNCTION wlate", "2BP01").await;
    ok(root, "INSERT INTO tl (v) VALUES (1)").await;
    ok(
        root,
        "CREATE FUNCTION gate2(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT 0'",
    )
    .await;
    for function in ["gate2", "hw2"] {
        refused(root, &format!("DROP FUNCTION {function}"), "2BP01").await;
    }
    ok(root, "INSERT INTO t2 VALUES (1)").await;
    let settled = nusadb_sql::sync_routine_dependencies(&*db.engine).unwrap();
    assert_eq!(
        (settled.recorded, settled.unanalyzed.len()),
        (0, 0),
        "{settled:?}"
    );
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
            "CREATE MATERIALIZED VIEW public.mva AS SELECT a3(6) AS x",
            "CREATE TRIGGER tg BEFORE INSERT ON tw FOR EACH ROW WHEN (a3(NEW.v) < 0) \
             EXECUTE FUNCTION skip()",
        ] {
            ok(&mut root, sql).await;
        }
        drop(root);
        // The session lets go of the engine on its own time, so wait on the clock, not on yields.
        for _ in 0..500 {
            if Arc::strong_count(&engine) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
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

/// A definition whose record also holds a row made from other text is read again as the database
/// opens, and a function it calls by its name alone is the one its own rows bind the name to: a
/// trigger's `WHEN` and a materialized view made under `app, public` keep calling `app.k`, never a
/// function of the name in the default schema.
#[tokio::test]
async fn opening_rereads_a_definition_with_the_functions_its_own_rows_bind() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE FUNCTION app.k(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN RETURN NEW; END $$",
        "CREATE TABLE tk (v INT)",
        "SET search_path = app, public",
        "CREATE TRIGGER tg BEFORE INSERT ON tk FOR EACH ROW WHEN (k(NEW.v) > 0) \
         EXECUTE FUNCTION tf()",
        "CREATE MATERIALIZED VIEW public.mk AS SELECT k(5) AS x",
        "RESET search_path",
        // A function of the name in the default schema, which the path of the opening finds.
        "CREATE FUNCTION k(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT -1'",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(
        calls_of(root, "tg").await,
        ["function|app|k", "function|public|tf"]
    );
    assert_eq!(calls_of(root, "mk").await, ["function|app|k"]);
    // A row each recorded from other text: the definitions are read again as the database opens.
    for (kind, schema, relation, name) in [
        ("trigger", "public", "tk", "tg"),
        ("materialized view", "", "", "mk"),
    ] {
        ok(
            root,
            &format!(
                "INSERT INTO {CATALOG} VALUES ('{kind}', '{schema}', '{relation}', '{name}', \
                 'function', 'public', 'k', '', 'other text')"
            ),
        )
        .await;
    }
    let synced = nusadb_sql::sync_routine_dependencies(&*db.engine).unwrap();
    assert_eq!(
        (synced.recorded, synced.unanalyzed.len()),
        (2, 0),
        "{synced:?}"
    );
    assert_eq!(
        calls_of(root, "tg").await,
        ["function|app|k", "function|public|tf"]
    );
    assert_eq!(calls_of(root, "mk").await, ["function|app|k"]);
    refused(root, "DROP FUNCTION app.k", "2BP01").await;
    ok(root, "DROP FUNCTION k").await;
    ok(root, "REFRESH MATERIALIZED VIEW mk").await;
    assert_eq!(ok(root, "SELECT x FROM mk").await, [[Some("5".to_owned())]]);
    ok(root, "INSERT INTO tk VALUES (3)").await;
    assert_eq!(ok(root, "SELECT v FROM tk").await, [[Some("3".to_owned())]]);
}
