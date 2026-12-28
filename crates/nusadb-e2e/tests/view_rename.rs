//! `ALTER VIEW v RENAME TO w` (also written `ALTER TABLE` or `ALTER INDEX`) gives a plain view a new
//! name in its schema. The view keeps its definition and column names, its check option, what the
//! names of its body were bound to, its owner, its grants, its comment, its `INSTEAD OF` triggers
//! and the functions it calls. A definition that names the view in its text refuses the rename. `ALTER SEQUENCE ... RENAME TO` and `ALTER INDEX ... RENAME TO`
//! of a sequence or an index are refused as unsupported once the relation is found and the session
//! may rename it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{BackendMessage, FrontendMessage};
use wire_session::{Conn, DENIED, Db, WRONG_KIND, ok, one, refused, session};

/// Run `sql` and return its command tag, panicking on an error.
async fn tag(conn: &mut Conn, sql: &str) -> String {
    wire_session::send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut tag = None;
    loop {
        match wire_session::next(conn).await {
            BackendMessage::CommandComplete { tag: t } => tag = Some(t),
            BackendMessage::Error { code, message, .. } => panic!("`{sql}`: {code} {message}"),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    tag.unwrap()
}

/// The `schema.name` of every view the session is shown, in order.
async fn views(conn: &mut Conn) -> String {
    one(
        conn,
        "SELECT coalesce(string_agg(table_schema || '.' || table_name, ',' \
         ORDER BY table_schema, table_name), '') FROM information_schema.views \
         WHERE table_schema <> 'information_schema'",
    )
    .await
}

/// A table `t` (rows 1/10 and 2/20) that `owner` may read and write and `alice` read (a view reads
/// its tables with its reader's rights), a log table `lg` `owner` may write, and `CREATE` on
/// `public` and on a schema `app` for `owner`.
async fn base(db: &mut Db) {
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
        "INSERT INTO t VALUES (1, 10), (2, 20)",
        "CREATE TABLE lg (k TEXT, id INT)",
        "GRANT SELECT, INSERT ON t TO owner",
        "GRANT SELECT ON t TO alice",
        "GRANT INSERT, SELECT ON lg TO owner",
        "GRANT CREATE ON SCHEMA public TO owner",
        "CREATE SCHEMA app",
        "GRANT USAGE, CREATE ON SCHEMA app TO owner",
        "GRANT USAGE ON SCHEMA app TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
}

#[tokio::test]
async fn a_renamed_view_keeps_its_definition_owner_grants_and_comment() {
    let mut db = Db::new().await;
    base(&mut db).await;
    for sql in [
        "CREATE VIEW v (a, b) AS SELECT id, v FROM t WHERE v > 0 WITH CHECK OPTION",
        "COMMENT ON VIEW v IS 'the view'",
        "GRANT SELECT ON v TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    assert_eq!(
        tag(&mut db.owner, "ALTER VIEW v RENAME TO w").await,
        "ALTER VIEW"
    );
    // The definition, its column names and its check option.
    assert_eq!(
        one(
            &mut db.owner,
            "SELECT string_agg(a || ':' || b, ',' ORDER BY a) FROM w"
        )
        .await,
        "1:10,2:20"
    );
    refused(&mut db.owner, "SELECT a FROM v", "42P01").await;
    refused(&mut db.owner, "INSERT INTO w VALUES (3, -1)", "44000").await;
    ok(&mut db.owner, "INSERT INTO w VALUES (3, 30)").await;
    assert_eq!(views(&mut db.owner).await, "public.w");
    // Its comment, owner and grants, table-wide and on a column.
    assert_eq!(
        one(
            &mut db.owner,
            "SELECT description FROM information_schema.nusadb_comments \
             WHERE object_name = 'w'"
        )
        .await,
        "the view"
    );
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM information_schema.nusadb_comments WHERE object_name = 'v'"
        )
        .await,
        "0"
    );
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(object || ' ' || owner, ',') FROM nusadb_owners \
             WHERE object IN ('public.v', 'public.w')"
        )
        .await,
        "public.w owner"
    );
    assert_eq!(
        one(
            &mut db.alice,
            "SELECT string_agg(a || ':' || b, ',' ORDER BY a) FROM w"
        )
        .await,
        "1:10,2:20,3:30"
    );
    assert_eq!(views(&mut db.alice).await, "public.w");
    refused(&mut db.alice, "INSERT INTO w VALUES (4, 40)", DENIED).await;
    refused(&mut db.alice, "ALTER VIEW w RENAME TO x", DENIED).await;
    refused(&mut db.alice, "DROP VIEW w", DENIED).await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(grantee || ' ' || privilege, ',' ORDER BY grantee, privilege) \
             FROM nusadb_privileges WHERE object IN ('public.v', 'public.w')"
        )
        .await,
        "alice SELECT"
    );
    // Given to another owner under the new name, who drops it; nothing is left under the old name.
    ok(&mut db.root, "ALTER VIEW w OWNER TO alice").await;
    ok(&mut db.alice, "DROP VIEW w").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_owners WHERE object IN ('public.v', 'public.w')"
        )
        .await,
        "0"
    );
    ok(&mut db.owner, "CREATE VIEW v AS SELECT 1 AS one").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(object || ' ' || owner, ',') FROM nusadb_owners \
             WHERE object IN ('public.v', 'public.w')"
        )
        .await,
        "public.v owner"
    );
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_privileges WHERE object IN ('public.v', 'public.w')"
        )
        .await,
        "0"
    );
}

#[tokio::test]
async fn a_renamed_view_reads_what_its_names_were_bound_to_and_keeps_its_triggers() {
    let mut db = Db::new().await;
    base(&mut db).await;
    for sql in [
        "CREATE TABLE app.t (id INT PRIMARY KEY, v INT)",
        "INSERT INTO app.t VALUES (1, 999)",
        "GRANT SELECT ON app.t TO owner",
    ] {
        ok(&mut db.root, sql).await;
    }
    // Made with only `public` on the path, the view's `t` is `public.t`, whoever reads it.
    ok(&mut db.owner, "CREATE VIEW app.vv AS SELECT id, v FROM t").await;
    ok(
        &mut db.owner,
        "CREATE TRIGGER vi INSTEAD OF INSERT ON app.vv FOR EACH ROW INSERT INTO public.lg VALUES ('k', NEW.id)",
    )
    .await;
    ok(&mut db.owner, "SET search_path = app, public").await;
    let read = "SELECT string_agg(id || ':' || v, ',' ORDER BY id) FROM app.";
    assert_eq!(one(&mut db.owner, &format!("{read}vv")).await, "1:10,2:20");
    assert_eq!(
        tag(&mut db.owner, "ALTER VIEW vv RENAME TO ww").await,
        "ALTER VIEW"
    );
    assert_eq!(one(&mut db.owner, &format!("{read}ww")).await, "1:10,2:20");
    ok(&mut db.owner, "RESET search_path").await;
    assert_eq!(one(&mut db.owner, &format!("{read}ww")).await, "1:10,2:20");
    assert_eq!(views(&mut db.owner).await, "app.ww");
    refused(&mut db.owner, "SELECT id FROM app.vv", "42P01").await;
    // The INSTEAD OF trigger fires under the new name.
    ok(&mut db.owner, "INSERT INTO app.ww VALUES (7, 7)").await;
    assert_eq!(one(&mut db.owner, "SELECT k || id FROM lg").await, "k7");
    ok(&mut db.owner, "DROP TRIGGER vi ON app.ww").await;
    // Without it, the write goes through to the table the view was bound to.
    ok(&mut db.owner, "INSERT INTO app.ww VALUES (8, 8)").await;
    assert_eq!(
        one(
            &mut db.owner,
            "SELECT string_agg(CAST(id AS TEXT), ',' ORDER BY id) FROM public.t"
        )
        .await,
        "1,2,8"
    );
    // `ALTER TABLE` and `ALTER INDEX` rename a view as well, each reporting its own statement.
    assert_eq!(
        tag(&mut db.owner, "ALTER TABLE app.ww RENAME TO xx").await,
        "ALTER TABLE"
    );
    assert_eq!(
        tag(&mut db.owner, "ALTER INDEX app.xx RENAME TO yy").await,
        "ALTER INDEX"
    );
    assert_eq!(
        one(&mut db.owner, &format!("{read}yy")).await,
        "1:10,2:20,8:8"
    );
    assert_eq!(views(&mut db.owner).await, "app.yy");
    // The schema takes the renamed view with it.
    refused(&mut db.root, "DROP SCHEMA app", "2BP01").await;
    ok(&mut db.root, "DROP SCHEMA app CASCADE").await;
    assert_eq!(views(&mut db.root).await, "");
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_owners WHERE object LIKE 'app.%'"
        )
        .await,
        "0"
    );
}

#[tokio::test]
async fn a_function_a_renamed_view_calls_stays_in_use() {
    let mut db = Db::new().await;
    base(&mut db).await;
    ok(
        &mut db.root,
        "CREATE FUNCTION dbl(x INT) RETURNS INT LANGUAGE SQL AS $$ SELECT x * 2 $$",
    )
    .await;
    ok(
        &mut db.owner,
        "CREATE VIEW calls AS SELECT dbl(id) AS d FROM t",
    )
    .await;
    ok(&mut db.owner, "ALTER VIEW calls RENAME TO calls2").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(kind || ' ' || name || ' ' || routine_name, ',') \
             FROM nusadb_dependencies"
        )
        .await,
        "view calls2 dbl"
    );
    refused(&mut db.root, "DROP FUNCTION dbl(INT)", "2BP01").await;
    assert_eq!(
        one(
            &mut db.owner,
            "SELECT string_agg(CAST(d AS TEXT), ',' ORDER BY d) FROM calls2"
        )
        .await,
        "2,4"
    );
    ok(&mut db.owner, "DROP VIEW calls2").await;
    ok(&mut db.root, "DROP FUNCTION dbl(INT)").await;
}

#[tokio::test]
async fn a_view_rename_is_refused_for_a_wrong_kind_a_taken_name_or_a_dependent() {
    let mut db = Db::new().await;
    base(&mut db).await;
    for sql in [
        "CREATE SEQUENCE s",
        "CREATE INDEX i ON t (v)",
        "CREATE VIEW other AS SELECT 1 AS one",
        "CREATE VIEW app.u AS SELECT 1 AS one",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.owner, "CREATE VIEW v AS SELECT id FROM t").await;
    // A role that does not own the view, missing or of another kind.
    refused(&mut db.alice, "ALTER VIEW v RENAME TO w", DENIED).await;
    refused(&mut db.alice, "ALTER TABLE v RENAME TO w", DENIED).await;
    refused(&mut db.alice, "ALTER VIEW nosuch RENAME TO w", "42P01").await;
    refused(&mut db.owner, "ALTER VIEW t RENAME TO w", DENIED).await;
    refused(&mut db.root, "ALTER VIEW t RENAME TO w", WRONG_KIND).await;
    refused(&mut db.root, "ALTER VIEW s RENAME TO w", WRONG_KIND).await;
    refused(&mut db.root, "ALTER VIEW i RENAME TO w", WRONG_KIND).await;
    refused(&mut db.root, "ALTER VIEW app.nosuch RENAME TO w", "42P01").await;
    ok(&mut db.root, "ALTER VIEW IF EXISTS nosuch RENAME TO w").await;
    // A name any relation of the schema holds, the view's own included.
    for taken in ["t", "s", "i", "other", "v"] {
        refused(
            &mut db.owner,
            &format!("ALTER VIEW v RENAME TO {taken}"),
            "42P07",
        )
        .await;
    }
    // A name of the reserved catalog namespace.
    refused(&mut db.owner, "ALTER VIEW v RENAME TO nusadb_x", DENIED).await;
    // A schema-qualified new name, and a column rename.
    refused(&mut db.owner, "ALTER VIEW v RENAME TO app.w", "42601").await;
    refused(&mut db.owner, "ALTER VIEW v RENAME COLUMN id TO k", "0A000").await;
    // A read-only transaction.
    ok(&mut db.owner, "BEGIN READ ONLY").await;
    refused(&mut db.owner, "ALTER VIEW v RENAME TO w", "25006").await;
    ok(&mut db.owner, "ROLLBACK").await;
    // A definition that names the view in its text.
    for (make, drop) in [
        ("CREATE VIEW over_v AS SELECT id FROM v", "DROP VIEW over_v"),
        (
            "CREATE MATERIALIZED VIEW mv AS SELECT id FROM v",
            "DROP MATERIALIZED VIEW mv",
        ),
        (
            "CREATE FUNCTION readv() RETURNS BIGINT LANGUAGE SQL AS $$ SELECT (SELECT count(*) FROM v) $$",
            "DROP FUNCTION readv()",
        ),
        (
            "CREATE TRIGGER tv AFTER INSERT ON lg FOR EACH ROW INSERT INTO lg SELECT 'x', id FROM v WHERE false",
            "DROP TRIGGER tv ON lg",
        ),
    ] {
        ok(&mut db.root, make).await;
        refused(&mut db.owner, "ALTER VIEW v RENAME TO w", "2BP01").await;
        ok(&mut db.root, drop).await;
    }
    ok(&mut db.owner, "ALTER VIEW v RENAME TO w").await;
    assert_eq!(views(&mut db.root).await, "app.u,public.other,public.w");
}

#[tokio::test]
async fn a_view_rename_rolls_back_with_its_transaction_or_savepoint() {
    let mut db = Db::new().await;
    base(&mut db).await;
    ok(&mut db.owner, "CREATE VIEW v AS SELECT id FROM t").await;
    ok(&mut db.owner, "COMMENT ON VIEW v IS 'kept'").await;
    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "ALTER VIEW v RENAME TO w").await;
    assert_eq!(views(&mut db.owner).await, "public.w");
    // Another session sees the view under its old name until the rename commits.
    assert_eq!(views(&mut db.root).await, "public.v");
    refused(&mut db.root, "DROP VIEW v", "40001").await;
    ok(&mut db.owner, "ROLLBACK").await;
    assert_eq!(views(&mut db.owner).await, "public.v");
    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "SAVEPOINT sp").await;
    ok(&mut db.owner, "ALTER VIEW v RENAME TO w").await;
    ok(&mut db.owner, "ROLLBACK TO SAVEPOINT sp").await;
    assert_eq!(views(&mut db.owner).await, "public.v");
    ok(&mut db.owner, "ALTER VIEW v RENAME TO x").await;
    ok(&mut db.owner, "COMMIT").await;
    assert_eq!(views(&mut db.root).await, "public.x");
    assert_eq!(
        one(
            &mut db.root,
            "SELECT object_name || ' ' || description FROM information_schema.nusadb_comments"
        )
        .await,
        "x kept"
    );
    // Back and forth in one transaction.
    ok(&mut db.owner, "BEGIN").await;
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM x").await, "2");
    ok(&mut db.owner, "ALTER VIEW x RENAME TO y").await;
    ok(&mut db.owner, "ALTER VIEW y RENAME TO x").await;
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM x").await, "2");
    ok(&mut db.owner, "COMMIT").await;
    assert_eq!(views(&mut db.root).await, "public.x");
}

/// A view of the default schema may not take a name that holds a dot, by `CREATE` or by a rename; a
/// view of another schema may, and is told from the views its name reads like.
#[tokio::test]
async fn a_default_schema_view_whose_name_holds_a_dot_is_told_from_another_schemas_view() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA a",
        "CREATE VIEW a.c AS SELECT 2 AS x",
        "CREATE VIEW v AS SELECT 1 AS x",
    ] {
        ok(root, sql).await;
    }
    refused(root, "CREATE VIEW \"a.b\" AS SELECT 1 AS x", "42602").await;
    refused(root, "ALTER VIEW v RENAME TO \"a.c\"", "42602").await;
    refused(root, "ALTER VIEW v RENAME TO \"a.d\"", "42602").await;
    // `a.b` is the view `b` of schema `a`, which does not exist.
    refused(root, "ALTER VIEW a.b RENAME TO z", "42P01").await;
    ok(root, "ALTER VIEW a.c RENAME TO \"c.d\"").await;
    assert_eq!(one(root, "SELECT x FROM a.\"c.d\"").await, "2");
    refused(root, "SELECT x FROM a.c", "42P01").await;
    refused(root, "SELECT x FROM \"c.d\"", "42P01").await;
    ok(root, "ALTER VIEW a.\"c.d\" RENAME TO e").await;
    assert_eq!(one(root, "SELECT x FROM a.e").await, "2");
    assert_eq!(one(root, "SELECT x FROM v").await, "1");
    assert_eq!(views(root).await, "a.e,public.v");
}

#[tokio::test]
async fn sequences_and_indexes_keep_their_names() {
    let mut db = Db::new().await;
    base(&mut db).await;
    for sql in [
        "CREATE SEQUENCE s",
        "CREATE INDEX i ON t (v)",
        "CREATE SEQUENCE app.s",
        "CREATE TABLE app.at (id INT)",
        "CREATE INDEX ai ON app.at (id)",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.owner, "CREATE VIEW v AS SELECT id FROM t").await;
    // Found and owned, then refused as unsupported.
    for sql in [
        "ALTER SEQUENCE s RENAME TO s2",
        "ALTER SEQUENCE app.s RENAME TO s2",
        "ALTER TABLE s RENAME TO s2",
        "ALTER INDEX i RENAME TO j",
        "ALTER INDEX app.ai RENAME TO j",
        "ALTER TABLE i RENAME TO j",
    ] {
        refused(&mut db.root, sql, "0A000").await;
    }
    // A role that does not own them is told so first.
    for sql in [
        "ALTER SEQUENCE s RENAME TO s2",
        "ALTER INDEX i RENAME TO j",
        "ALTER TABLE s RENAME TO s2",
    ] {
        refused(&mut db.alice, sql, DENIED).await;
    }
    // Missing, and of another kind.
    refused(&mut db.root, "ALTER SEQUENCE nosuch RENAME TO s2", "42P01").await;
    refused(&mut db.root, "ALTER INDEX nosuch RENAME TO j", "42P01").await;
    // An index of a schema the search path does not name is not found by its bare name.
    refused(&mut db.root, "ALTER INDEX ai RENAME TO j", "42P01").await;
    ok(&mut db.root, "ALTER SEQUENCE IF EXISTS nosuch RENAME TO s2").await;
    ok(&mut db.root, "ALTER INDEX IF EXISTS nosuch RENAME TO j").await;
    refused(&mut db.root, "ALTER SEQUENCE t RENAME TO s2", WRONG_KIND).await;
    refused(&mut db.root, "ALTER SEQUENCE v RENAME TO s2", WRONG_KIND).await;
    // Nothing changed; the other actions of these statements work as before.
    ok(&mut db.root, "ALTER SEQUENCE s RESTART WITH 5").await;
    assert_eq!(one(&mut db.root, "SELECT nextval('s')").await, "5");
    ok(&mut db.root, "DROP INDEX i").await;
    // `ALTER INDEX` renames a table, as `ALTER TABLE` does.
    ok(&mut db.root, "ALTER INDEX lg RENAME TO lg2").await;
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM lg2").await, "0");
}

#[tokio::test]
async fn a_renamed_view_survives_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&path).unwrap());
        let mut root = wire_session::open(&engine, wire_session::ROOT).await;
        for sql in [
            "CREATE ROLE alice LOGIN",
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t VALUES (1, 10)",
            "CREATE SCHEMA app",
            "CREATE TABLE app.t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO app.t VALUES (1, 999)",
            "GRANT SELECT ON t TO alice",
            "CREATE VIEW app.v AS SELECT id, v FROM t",
            "GRANT USAGE ON SCHEMA app TO alice",
            "GRANT SELECT ON app.v TO alice",
            "COMMENT ON VIEW app.v IS 'kept'",
            "ALTER VIEW app.v RENAME TO w",
        ] {
            ok(&mut root, sql).await;
        }
        drop(root);
        for _ in 0..1000 {
            if Arc::strong_count(&engine) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(Arc::strong_count(&engine), 1, "the session did not end");
    }
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&path).unwrap());
    let mut root = wire_session::open(&engine, wire_session::ROOT).await;
    let mut alice = wire_session::open(&engine, "alice").await;
    ok(&mut alice, "SET search_path = app, public").await;
    assert_eq!(one(&mut alice, "SELECT v FROM app.w").await, "10");
    assert_eq!(views(&mut root).await, "app.w");
    assert_eq!(
        one(
            &mut root,
            "SELECT object_schema || '.' || object_name || ' ' || description \
             FROM information_schema.nusadb_comments"
        )
        .await,
        "app.w kept"
    );
    refused(&mut root, "SELECT v FROM app.v", "42P01").await;
    let _ = session;
}
