//! Names holding a dot, and the owner and grant keys they make.
//!
//! The owner, grant and comment catalogs key an object `schema.name` (a default-schema view or
//! routine by its name alone) and read the key back at its first dot. A schema name, and the name
//! of a default-schema view, function or procedure, may therefore not hold a dot (`42602`); any
//! other name may.
//!
//! The fixture `dotted_names.wal` is the log of a data directory an earlier release wrote, which
//! allowed such names:
//!
//! - `bob` made the table `"app.w"` (granting `SELECT` to `carol`), the table `t`, the view `v`,
//!   the function `"app.f"()` (with `EXECUTE` revoked from `PUBLIC`), the view `"app.v"` and the
//!   table `keep` (granting `SELECT` to `carol`), all in the default schema;
//! - `mallory`, with `CREATEDB` and `CREATE` on `public`, then made the schema `"public.app"` with
//!   the tables `w` and `v`, the view `"public.t"`, the schema `app` and the function `app.f()`,
//!   each filed under a key one of `bob`'s objects already had.
//!
//! Opened by this release, every object under such a key is a superuser's alone until a
//! superuser renames, moves or drops what made it ambiguous and the database is opened again.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::path::Path;
use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{BackendMessage, Connection, FrontendMessage, handle_client};
use tokio::task::JoinHandle;
use wire_session::{Conn, DENIED, Db, ROOT, next, ok, open, refused, run, send, session};

/// The SQLSTATE of a name this release does not accept.
const INVALID_NAME: &str = "42602";

/// The rows of `sql`, each row's cells joined with `|` (`NULL` as `-`), in the order returned.
async fn lines(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.clone().unwrap_or_else(|| "-".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[tokio::test]
async fn a_dot_is_refused_in_schema_names_and_default_schema_view_and_routine_names() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA \"public.app\"",
        "CREATE SCHEMA IF NOT EXISTS \"a.b\"",
        "CREATE VIEW \"app.v\" AS SELECT 1 AS x",
        "CREATE OR REPLACE VIEW public.\"public.v\" AS SELECT 1 AS x",
        "CREATE FUNCTION \"app.f\"() RETURNS INT LANGUAGE sql AS 'SELECT 1'",
        "CREATE OR REPLACE FUNCTION public.\"app.f\"() RETURNS INT LANGUAGE sql AS 'SELECT 1'",
        "CREATE PROCEDURE \"app.p\"() LANGUAGE sql AS 'SELECT 1'",
    ] {
        refused(root, sql, INVALID_NAME).await;
    }
    ok(root, "CREATE VIEW v AS SELECT 1 AS x").await;
    refused(root, "ALTER VIEW v RENAME TO \"app.v\"", INVALID_NAME).await;
    // Any other name may hold a dot: a table of the default schema, a view or routine of another.
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE \"app.w\" (x INT)",
        "CREATE VIEW s.\"a.v\" AS SELECT 2 AS x",
        "CREATE FUNCTION s.\"a.f\"() RETURNS INT LANGUAGE sql AS 'SELECT 3'",
        "CREATE PROCEDURE s.\"a.p\"() LANGUAGE sql AS 'SELECT 1'",
        "ALTER VIEW s.\"a.v\" RENAME TO \"b.v\"",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(lines(root, "SELECT * FROM s.\"b.v\"").await, ["2"]);
    assert_eq!(lines(root, "SELECT s.\"a.f\"()").await, ["3"]);
    ok(root, "CALL s.\"a.p\"()").await;
    assert_eq!(
        lines(
            root,
            "SELECT schema_name FROM information_schema.schemata WHERE schema_name LIKE '%.%'"
        )
        .await,
        Vec::<String>::new()
    );
}

/// A role allowed to create in `public` cannot give a view a name that files it under the key of
/// another role's table or view there, nor a role allowed to make schemas take another role's
/// default-schema routine through a schema named before the routine's dot.
#[tokio::test]
async fn a_new_name_never_takes_the_owner_key_of_another_roles_object() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE mallory LOGIN CREATEDB",
        "GRANT CREATE ON SCHEMA public TO bob",
        "GRANT CREATE ON SCHEMA public TO mallory",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut bob = session(&db, "bob").await;
    let mut mallory = session(&db, "mallory").await;
    for sql in [
        "CREATE TABLE t (a INT)",
        "INSERT INTO t VALUES (7)",
        "CREATE VIEW v AS SELECT 'bob-view' AS s",
        "CREATE MATERIALIZED VIEW mv AS SELECT 'bob-mv' AS s",
    ] {
        ok(&mut bob, sql).await;
    }
    for name in ["t", "v", "mv"] {
        refused(
            &mut mallory,
            &format!("CREATE VIEW \"public.{name}\" AS SELECT 1 AS x"),
            INVALID_NAME,
        )
        .await;
    }
    refused(&mut mallory, "SELECT * FROM t", DENIED).await;
    refused(&mut mallory, "SELECT * FROM mv", DENIED).await;
    assert!(lines(&mut mallory, VIEWS).await.is_empty());
    assert_eq!(lines(&mut bob, "SELECT * FROM t").await, ["7"]);
    assert_eq!(lines(&mut bob, "SELECT * FROM v").await, ["bob-view"]);
    assert_eq!(lines(&mut bob, "SELECT * FROM mv").await, ["bob-mv"]);
    // A routine: the schema `app` and its `f` are free to make, and the default-schema `"app.f"`
    // they would share a key with cannot be.
    ok(&mut mallory, "CREATE SCHEMA app").await;
    ok(
        &mut mallory,
        "CREATE FUNCTION app.f() RETURNS TEXT LANGUAGE sql AS 'SELECT ''mallory'''",
    )
    .await;
    refused(
        &mut bob,
        "CREATE FUNCTION \"app.f\"() RETURNS TEXT LANGUAGE sql AS 'SELECT ''bob'''",
        INVALID_NAME,
    )
    .await;
    refused(
        &mut bob,
        "CREATE PROCEDURE \"app.f\"() LANGUAGE sql AS 'SELECT 1'",
        INVALID_NAME,
    )
    .await;
    assert_eq!(
        lines(
            &mut db.root,
            "SELECT kind, object, owner FROM nusadb_owners WHERE kind <> 'SCHEMA' ORDER BY 1, 2"
        )
        .await,
        [
            "FUNCTION|app.f|mallory",
            "TABLE|public.mv|bob",
            "TABLE|public.t|bob",
            "TABLE|public.v|bob",
        ]
    );
}

/// A trigger names its function `schema.name`, split where the routine's key is: at the first dot.
/// Making it needs `EXECUTE` on that function, and the trigger runs it.
#[tokio::test]
async fn a_trigger_runs_the_dotted_function_of_the_schema_it_names() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE carol LOGIN",
        "CREATE SCHEMA s",
        "GRANT USAGE ON SCHEMA s TO carol",
        "GRANT CREATE ON SCHEMA public TO carol",
        "CREATE TABLE lg (who TEXT, id INT)",
        "GRANT INSERT ON lg TO carol",
        "CREATE FUNCTION s.\"x.y\"() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO public.lg VALUES ('xy', NEW.id); RETURN NEW; END $$",
        "CREATE FUNCTION s.y() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO public.lg VALUES ('y', NEW.id); RETURN NEW; END $$",
        "REVOKE EXECUTE ON FUNCTION s.\"x.y\"() FROM PUBLIC",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut carol = session(&db, "carol").await;
    ok(&mut carol, "CREATE TABLE ct (id INT)").await;
    let trigger = "CREATE TRIGGER tr AFTER INSERT ON ct FOR EACH ROW EXECUTE FUNCTION s.\"x.y\"()";
    refused(&mut carol, trigger, DENIED).await;
    ok(
        &mut db.root,
        "GRANT EXECUTE ON FUNCTION s.\"x.y\"() TO carol",
    )
    .await;
    ok(&mut carol, trigger).await;
    ok(&mut carol, "INSERT INTO ct VALUES (5)").await;
    assert_eq!(lines(&mut db.root, "SELECT * FROM lg").await, ["xy|5"]);
}

/// A copy of the fixture's log in `dir`, opened as a server opens a database: the ambiguous keys
/// are read before any session connects.
fn legacy_engine(dir: &Path) -> Arc<dyn StorageEngine> {
    let wal = dir.join("btree.wal");
    if !wal.exists() {
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dotted_names.wal"),
            &wal,
        )
        .expect("copy the fixture");
    }
    let engine: Arc<dyn StorageEngine> =
        Arc::new(BtreeEngine::open(&wal).expect("open the engine"));
    nusadb_sql::record_legacy_routines(&*engine).expect("record the routines");
    nusadb_sql::note_ambiguous_keys(&engine).expect("read the ambiguous keys");
    engine
}

/// [`open`], also handing back the task serving the connection, so a test can wait for it to end
/// before it opens the database again.
async fn open_held(
    engine: &Arc<dyn StorageEngine>,
    user: &str,
) -> (Conn, JoinHandle<std::io::Result<()>>) {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
    let mut conn = Connection::new(client);
    send(
        &mut conn,
        FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: user.to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    while !matches!(next(&mut conn).await, BackendMessage::ReadyForQuery(_)) {}
    (conn, handle)
}

const VIEWS: &str = "SELECT table_name, view_definition FROM information_schema.views ORDER BY 1";

#[tokio::test]
async fn objects_under_keys_an_earlier_release_made_ambiguous_are_a_superusers() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    let owners_before = lines(
        &mut root,
        "SELECT kind, object, owner FROM nusadb_owners ORDER BY 1, 2",
    )
    .await;
    // The rows are as the earlier release left them: nothing is rewritten at open.
    assert_eq!(
        owners_before,
        [
            "FUNCTION|app.f|mallory",
            "SCHEMA|app|mallory",
            "SCHEMA|public.app|mallory",
            "TABLE|app.v|bob",
            "TABLE|public.app.v|mallory",
            "TABLE|public.app.w|mallory",
            "TABLE|public.keep|bob",
            "TABLE|public.t|mallory",
            "TABLE|public.v|bob",
        ]
    );
    let mut mallory = open(&engine, "mallory").await;
    for sql in [
        "SELECT * FROM public.\"app.w\"",
        "SELECT * FROM \"public.app\".w",
        "SELECT * FROM \"public.app\".v",
        "SELECT * FROM t",
        "SELECT \"app.f\"()",
        "SELECT app.f()",
        "DROP TABLE \"public.app\".w",
        "DROP SCHEMA \"public.app\" CASCADE",
        "CREATE TABLE \"public.app\".z (x INT)",
        "CREATE TABLE \"app.zz\" (x INT)",
        "GRANT SELECT ON \"public.app\".w TO carol",
    ] {
        refused(&mut mallory, sql, DENIED).await;
    }
    assert!(lines(&mut mallory, VIEWS).await.is_empty());
    assert!(
        lines(
            &mut mallory,
            "SELECT table_name FROM information_schema.tables ORDER BY 1"
        )
        .await
        .is_empty()
    );
    assert_eq!(
        lines(
            &mut mallory,
            "SELECT schema_name FROM information_schema.schemata ORDER BY 1"
        )
        .await,
        ["app", "information_schema", "public"]
    );
    // `bob`'s objects under those keys are a superuser's too; the rest stay his.
    let mut bob = open(&engine, "bob").await;
    for sql in [
        "SELECT * FROM \"app.w\"",
        "SELECT * FROM t",
        "SELECT \"app.f\"()",
    ] {
        refused(&mut bob, sql, DENIED).await;
    }
    assert_eq!(lines(&mut bob, "SELECT * FROM v").await, ["bob-view"]);
    assert_eq!(lines(&mut bob, "SELECT * FROM keep").await, ["1"]);
    assert_eq!(lines(&mut bob, VIEWS).await, ["v|SELECT 'bob-view' AS s"]);
    let mut carol = open(&engine, "carol").await;
    refused(&mut carol, "SELECT * FROM \"app.w\"", DENIED).await;
    assert_eq!(lines(&mut carol, "SELECT * FROM keep").await, ["1"]);
    assert!(
        lines(
            &mut carol,
            "SELECT table_name FROM information_schema.table_privileges \
             WHERE table_name <> 'keep'"
        )
        .await
        .is_empty()
    );
    // A superuser reads and changes every one of them.
    assert_eq!(
        lines(&mut root, "SELECT * FROM \"app.w\"").await,
        ["bob-row"]
    );
    assert_eq!(lines(&mut root, "SELECT \"app.f\"()").await, ["bob-fn"]);
    assert_eq!(
        lines(&mut root, VIEWS).await,
        [
            "app.v|SELECT 'bobview-secret' AS s",
            "t|SELECT 1 AS x",
            "v|SELECT 'bob-view' AS s"
        ]
    );
    assert_eq!(
        lines(
            &mut root,
            "SELECT kind, object, owner FROM nusadb_owners ORDER BY 1, 2"
        )
        .await,
        owners_before
    );
}

/// A superuser takes the objects out of the ambiguous keys (drops the dotted schema and the view
/// named after the default schema, renames the dotted view, makes the function again under a name
/// of its own); once the database is opened again, the objects are given back to their owner.
#[tokio::test]
async fn a_superuser_moves_the_objects_out_and_gives_them_back() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = legacy_engine(dir.path());
        let (mut root, root_task) = open_held(&engine, ROOT).await;
        for sql in [
            "DROP SCHEMA \"public.app\" CASCADE",
            "DROP VIEW \"public.t\"",
            "DROP SCHEMA app CASCADE",
            "ALTER VIEW \"app.v\" RENAME TO app_v",
            "CREATE FUNCTION app_f() RETURNS TEXT LANGUAGE sql AS 'SELECT ''bob-fn'''",
            "DROP FUNCTION \"app.f\"()",
        ] {
            ok(&mut root, sql).await;
        }
        // Until the database is opened again, the keys stay a superuser's.
        let (mut bob, bob_task) = open_held(&engine, "bob").await;
        refused(&mut bob, "SELECT * FROM \"app.w\"", DENIED).await;
        // The renamed view took none of the rows under its old key.
        assert_eq!(lines(&mut bob, VIEWS).await, ["v|SELECT 'bob-view' AS s"]);
        drop((root, bob));
        root_task.await.unwrap().unwrap();
        bob_task.await.unwrap().unwrap();
    }
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    for sql in [
        "ALTER TABLE \"app.w\" OWNER TO bob",
        "ALTER TABLE t OWNER TO bob",
        "ALTER VIEW app_v OWNER TO bob",
        "ALTER FUNCTION app_f() OWNER TO bob",
        "GRANT SELECT ON \"app.w\" TO carol",
    ] {
        ok(&mut root, sql).await;
    }
    let mut bob = open(&engine, "bob").await;
    assert_eq!(
        lines(&mut bob, "SELECT * FROM \"app.w\"").await,
        ["bob-row"]
    );
    assert_eq!(lines(&mut bob, "SELECT * FROM t").await, ["7"]);
    assert_eq!(lines(&mut bob, "SELECT app_f()").await, ["bob-fn"]);
    assert_eq!(
        lines(&mut bob, VIEWS).await,
        [
            "app_v|SELECT 'bobview-secret' AS s",
            "v|SELECT 'bob-view' AS s"
        ]
    );
    let mut carol = open(&engine, "carol").await;
    assert_eq!(
        lines(&mut carol, "SELECT * FROM \"app.w\"").await,
        ["bob-row"]
    );
    let mut mallory = open(&engine, "mallory").await;
    refused(&mut mallory, "SELECT * FROM \"app.w\"", DENIED).await;
    assert!(run(&mut mallory, "SELECT * FROM t").await.is_err());
}

/// Tables, sequences and functions whose names hold a dot, in `public` and in the schema `x`, with
/// grants to `bob` on the first and to `carol` on the second, a policy and comments.
async fn make_dotted_objects(db: &mut Db) {
    for sql in [
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE carol LOGIN",
        "CREATE SCHEMA a",
        "CREATE SCHEMA x",
        "GRANT USAGE ON SCHEMA a, x TO bob, carol",
        "CREATE TABLE \"a.t\" (x INT, y INT)",
        "CREATE TABLE x.\"a.t\" (x INT, y INT)",
        "INSERT INTO \"a.t\" VALUES (1, 2), (9, 9)",
        "INSERT INTO x.\"a.t\" VALUES (3, 4)",
        "CREATE SEQUENCE \"a.q\"",
        "CREATE SEQUENCE x.\"a.q\"",
        "CREATE FUNCTION x.\"f.g\"() RETURNS INT LANGUAGE sql AS 'SELECT 5'",
        "CREATE FUNCTION x.f() RETURNS INT LANGUAGE sql AS 'SELECT 6'",
        "REVOKE EXECUTE ON FUNCTION x.\"f.g\"() FROM PUBLIC",
        "REVOKE EXECUTE ON FUNCTION x.f() FROM PUBLIC",
        "GRANT SELECT ON \"a.t\" TO bob",
        "GRANT SELECT (y) ON x.\"a.t\" TO carol",
        "GRANT USAGE ON SEQUENCE \"a.q\" TO bob",
        "GRANT USAGE ON SEQUENCE x.\"a.q\" TO carol",
        "GRANT EXECUTE ON FUNCTION x.\"f.g\"() TO bob",
        "ALTER FUNCTION x.f() OWNER TO carol",
        "ALTER TABLE \"a.t\" ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON \"a.t\" FOR SELECT USING (x = 1)",
        "COMMENT ON TABLE \"a.t\" IS 'public dotted'",
        "COMMENT ON TABLE x.\"a.t\" IS 'in x'",
        "COMMENT ON SEQUENCE \"a.q\" IS 'pq'",
        "COMMENT ON SEQUENCE x.\"a.q\" IS 'xq'",
        "COMMENT ON FUNCTION x.\"f.g\"() IS 'xfg'",
    ] {
        ok(&mut db.root, sql).await;
    }
}

/// Objects whose names hold a dot, in `public` and in another schema, keep their owners, grants,
/// column grants, policies and comments apart from each other's.
#[tokio::test]
async fn owners_grants_policies_and_comments_of_dotted_names_stay_with_their_object() {
    let mut db = Db::new().await;
    make_dotted_objects(&mut db).await;
    // Names whose catalog entries would be filed alike are refused, as before.
    refused(&mut db.root, "CREATE TABLE a.t (x INT)", "42P07").await;
    refused(&mut db.root, "CREATE SEQUENCE a.q", "42P07").await;
    let mut bob = session(&db, "bob").await;
    let mut carol = session(&db, "carol").await;
    assert_eq!(lines(&mut bob, "SELECT * FROM \"a.t\"").await, ["1|2"]);
    assert_eq!(lines(&mut bob, "SELECT nextval('\"a.q\"')").await, ["1"]);
    assert_eq!(lines(&mut bob, "SELECT x.\"f.g\"()").await, ["5"]);
    for sql in [
        "SELECT y FROM x.\"a.t\"",
        "SELECT nextval('x.\"a.q\"')",
        "SELECT x.f()",
    ] {
        refused(&mut bob, sql, DENIED).await;
    }
    assert_eq!(lines(&mut carol, "SELECT y FROM x.\"a.t\"").await, ["4"]);
    assert_eq!(
        lines(&mut carol, "SELECT nextval('x.\"a.q\"')").await,
        ["1"]
    );
    assert_eq!(lines(&mut carol, "SELECT x.f()").await, ["6"]);
    for sql in [
        "SELECT * FROM \"a.t\"",
        "SELECT x FROM x.\"a.t\"",
        "SELECT nextval('\"a.q\"')",
        "SELECT x.\"f.g\"()",
        "ALTER TABLE \"a.t\" ADD COLUMN z INT",
    ] {
        refused(&mut carol, sql, DENIED).await;
    }
    let comments = "SELECT object_type, object_name, description \
                    FROM information_schema.nusadb_comments ORDER BY 1, 2, 3";
    assert_eq!(
        lines(&mut bob, comments).await,
        [
            "FUNCTION|x.f.g|xfg",
            "SEQUENCE|q|pq",
            "TABLE|a.t|public dotted"
        ]
    );
    assert_eq!(
        lines(&mut carol, comments).await,
        ["SEQUENCE|a.q|xq", "TABLE|a.t|in x"]
    );
    assert_eq!(
        lines(
            &mut db.root,
            "SELECT table_schema, table_name, policy_name FROM information_schema.nusadb_policies"
        )
        .await,
        ["public|a.t|p"]
    );
    ok(&mut db.root, "REVOKE SELECT ON \"a.t\" FROM bob").await;
    ok(
        &mut db.root,
        "REVOKE USAGE ON SEQUENCE x.\"a.q\" FROM carol",
    )
    .await;
    refused(&mut bob, "SELECT * FROM \"a.t\"", DENIED).await;
    refused(&mut carol, "SELECT nextval('x.\"a.q\"')", DENIED).await;
    assert_eq!(lines(&mut bob, "SELECT nextval('\"a.q\"')").await, ["2"]);
    assert_eq!(lines(&mut carol, "SELECT y FROM x.\"a.t\"").await, ["4"]);
    assert_eq!(
        lines(
            &mut db.root,
            "SELECT kind, object, owner FROM nusadb_owners WHERE kind <> 'SCHEMA' ORDER BY 1, 2"
        )
        .await,
        [
            "FUNCTION|x.f|carol",
            "FUNCTION|x.f.g|nusadb-root",
            "SEQUENCE|a.q|nusadb-root",
            "SEQUENCE|x.a.q|nusadb-root",
            "TABLE|public.a.t|nusadb-root",
            "TABLE|x.a.t|nusadb-root",
        ]
    );
}
