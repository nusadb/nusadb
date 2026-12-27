//! A trigger's action statement resolves its names as they were when the trigger was made: its
//! unqualified tables, sequences and functions are bound to the schemas they resolved to then, and
//! any other name is looked up in the search path kept with the trigger. The search path and the
//! temporary objects of the role whose write fires it never change what it writes.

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
use wire_session::{Conn, Db, ROOT, next, ok, one, open, refusal, refused, send};

/// A schema `alice` that `alice` may create in, first on her default path, and an audit table
/// `alice` may write to.
async fn setup(db: &mut Db) {
    for sql in [
        "CREATE SCHEMA alice",
        "GRANT USAGE, CREATE ON SCHEMA alice TO alice",
        "CREATE TABLE audit (v INT)",
        "GRANT INSERT, SELECT ON audit TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
}

/// A row trigger's action keeps writing the audit table it was made over when the writer makes a
/// table of its name ahead of it on her path, puts her schema first, or has a temporary table of
/// the name; so do a statement trigger's and an `INSTEAD OF` trigger's.
#[tokio::test]
async fn a_trigger_action_writes_the_table_it_was_made_over() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for sql in [
        "CREATE TABLE orders (id INT)",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON orders TO alice",
        "CREATE TRIGGER t_ins AFTER INSERT ON orders FOR EACH ROW \
         INSERT INTO audit VALUES (NEW.id)",
        "CREATE TRIGGER t_del AFTER DELETE ON orders FOR EACH STATEMENT \
         INSERT INTO audit VALUES (-1)",
        "CREATE VIEW vorders AS SELECT id FROM orders",
        "GRANT INSERT ON vorders TO alice",
        "CREATE TRIGGER t_view INSTEAD OF INSERT ON vorders FOR EACH ROW \
         INSERT INTO audit VALUES (NEW.id + 1000)",
    ] {
        ok(&mut db.root, sql).await;
    }
    let alice = &mut db.alice;
    ok(alice, "CREATE TABLE alice.audit (v INT)").await;
    ok(alice, "INSERT INTO orders VALUES (1)").await;
    ok(alice, "SET search_path = alice, public").await;
    ok(alice, "INSERT INTO orders VALUES (2)").await;
    ok(alice, "CREATE TEMP TABLE audit (v INT)").await;
    ok(alice, "INSERT INTO orders VALUES (3)").await;
    ok(alice, "INSERT INTO vorders VALUES (4)").await;
    ok(alice, "DELETE FROM orders WHERE id = 1").await;
    assert_eq!(one(alice, "SELECT count(*) FROM alice.audit").await, "0");
    assert_eq!(one(alice, "SELECT count(*) FROM audit").await, "0");
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(v::TEXT, ',' ORDER BY v) FROM public.audit"
        )
        .await,
        "-1,1,2,3,1004"
    );
    // The record follows the catalog's declared columns: a query of the catalog reads every row.
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM nusadb_triggers").await,
        "3"
    );
    ok(&mut db.root, "SELECT * FROM nusadb_triggers").await;
}

/// The action's names are bound when the trigger is made: a table of the name made later in a
/// schema ahead on the path the trigger keeps is not written, a sequence of the name the writer
/// makes is not drawn from, and the bound table cannot be dropped or renamed under the trigger, so
/// no namesake is ever written. `CREATE OR REPLACE TRIGGER` binds the names again.
#[tokio::test]
async fn a_trigger_action_binds_its_names_and_holds_them() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for sql in [
        "CREATE SCHEMA app",
        "GRANT USAGE ON SCHEMA app TO alice",
        "CREATE SEQUENCE ids START 1",
        "GRANT USAGE ON SEQUENCE ids TO alice",
        "CREATE TABLE app.orders (id INT)",
        "GRANT INSERT ON app.orders TO alice",
        "SET search_path = app, public",
        "CREATE TRIGGER t_ins AFTER INSERT ON orders FOR EACH ROW \
         INSERT INTO audit VALUES (nextval('ids') * 100 + NEW.id)",
        "RESET search_path",
        // Made after the trigger, ahead of `public` on the path the trigger keeps.
        "CREATE TABLE app.audit (v INT)",
        "GRANT INSERT, SELECT ON app.audit TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    let alice = &mut db.alice;
    ok(alice, "CREATE SEQUENCE alice.ids START 50").await;
    ok(alice, "CREATE TABLE alice.audit (v INT)").await;
    ok(alice, "SET search_path = alice, app, public").await;
    ok(alice, "INSERT INTO app.orders VALUES (7)").await;
    assert_eq!(one(&mut db.root, "SELECT v FROM public.audit").await, "107");
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM app.audit").await,
        "0"
    );
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM alice.audit").await,
        "0"
    );
    // The bound table holds up its drop and its rename, and neither namesake is written.
    refused(&mut db.root, "DROP TABLE public.audit", "2BP01").await;
    refused(
        &mut db.root,
        "ALTER TABLE public.audit RENAME TO audit_old",
        "2BP01",
    )
    .await;
    ok(&mut db.alice, "INSERT INTO app.orders VALUES (8)").await;
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM public.audit").await,
        "2"
    );
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM app.audit").await,
        "0"
    );
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM alice.audit").await,
        "0"
    );
    // Made again, the trigger binds what its path finds now.
    for sql in [
        "SET search_path = app, public",
        "CREATE OR REPLACE TRIGGER t_ins AFTER INSERT ON orders FOR EACH ROW \
         INSERT INTO audit VALUES (NEW.id)",
        "RESET search_path",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.alice, "INSERT INTO app.orders VALUES (9)").await;
    assert_eq!(one(&mut db.root, "SELECT v FROM app.audit").await, "9");
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM alice.audit").await,
        "0"
    );
}

/// An `INSTEAD OF` trigger's action binds its names as a table's trigger does: the table it was
/// made over cannot be dropped under it, and the trigger goes with it under `CASCADE`, so a table
/// of the name another role makes in `public` is never written.
#[tokio::test]
async fn an_instead_of_trigger_action_holds_its_table() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for sql in [
        "CREATE SCHEMA io",
        "CREATE TABLE io.aud12 (v INT)",
        "GRANT USAGE ON SCHEMA io TO alice",
        "GRANT INSERT ON io.aud12 TO alice",
        "CREATE TABLE base12 (id INT)",
        "SET search_path = io, public",
        "CREATE VIEW public.v12 AS SELECT id FROM base12",
        "CREATE TRIGGER t12 INSTEAD OF INSERT ON public.v12 FOR EACH ROW \
         INSERT INTO aud12 VALUES (NEW.id)",
        "RESET search_path",
        "GRANT INSERT ON v12 TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.alice, "INSERT INTO v12 VALUES (1)").await;
    assert_eq!(one(&mut db.root, "SELECT v FROM io.aud12").await, "1");
    let message = refusal(&mut db.root, "DROP TABLE io.aud12", "2BP01").await;
    assert!(message.contains("trigger t12 on table v12"), "{message}");
    ok(&mut db.alice, "CREATE TABLE public.aud12 (v INT)").await;
    ok(&mut db.alice, "INSERT INTO v12 VALUES (2)").await;
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM io.aud12").await,
        "2"
    );
    ok(&mut db.root, "DROP TABLE io.aud12 CASCADE").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM information_schema.triggers WHERE trigger_name = 't12'"
        )
        .await,
        "0"
    );
    // With no trigger left, an insert goes through the view to its table, and the namesake stays
    // empty.
    ok(&mut db.alice, "INSERT INTO v12 VALUES (3)").await;
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM public.aud12").await,
        "0"
    );
}

/// A `DO` block is the session's own text: it resolves its names through the session's path.
#[tokio::test]
async fn a_do_block_resolves_through_the_session() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    let alice = &mut db.alice;
    ok(alice, "CREATE TABLE alice.audit (v INT)").await;
    ok(alice, "DO $$ BEGIN INSERT INTO audit VALUES (1); END $$").await;
    assert_eq!(one(alice, "SELECT count(*) FROM alice.audit").await, "1");
    assert_eq!(one(alice, "SELECT count(*) FROM public.audit").await, "0");
}

/// The engine over a copy of `tests/fixtures/triggers_from_an_earlier_release.wal`, a database the
/// previous release wrote. It holds the roles `owner` and `alice`, the schemas `owner` and `alice`
/// (`alice` may use both and create in her own) and:
///
/// - `public.audit (v INT)` and `owner.audit (v INT)`, both empty, which `alice` may write and
///   read;
/// - `public.sales (id INT)`, made by `nusadb-root`, with the trigger `t_sales` (`AFTER INSERT ...
///   FOR EACH ROW INSERT INTO audit VALUES (NEW.id)`), which `alice` may insert into;
/// - `public.orders (id INT)`, made by `owner`, with the trigger `t_orders` of the same action,
///   made by `owner`, which `alice` may insert into.
///
/// On that release `alice`'s inserts into both tables wrote `alice.audit`, a table she made.
fn legacy_engine(dir: &Path) -> Arc<dyn StorageEngine> {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/triggers_from_an_earlier_release.wal"),
        &wal,
    )
    .expect("copy the fixture");
    let engine: Arc<dyn StorageEngine> =
        Arc::new(BtreeEngine::open(&wal).expect("open the engine"));
    nusadb_sql::record_legacy_routines(&*engine).expect("record the routines");
    engine
}

/// A trigger an earlier release made resolves its action's names as if made under the default
/// path, with the owner of its table as `$user`: the writer's path and tables play no part.
#[tokio::test]
async fn a_trigger_an_earlier_release_made_resolves_through_the_default_path() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    let mut alice = open(&engine, "alice").await;
    ok(&mut alice, "CREATE TABLE alice.audit (v INT)").await;
    for (search_path, id) in [("\"$user\", public", 1), ("alice, public", 2)] {
        ok(&mut alice, &format!("SET search_path = {search_path}")).await;
        ok(&mut alice, &format!("INSERT INTO sales VALUES ({id})")).await;
        ok(
            &mut alice,
            &format!("INSERT INTO public.orders VALUES ({id})"),
        )
        .await;
    }
    ok(&mut alice, "CREATE TEMP TABLE audit (v INT)").await;
    ok(&mut alice, "INSERT INTO sales VALUES (3)").await;
    ok(&mut alice, "INSERT INTO public.orders VALUES (3)").await;
    assert_eq!(one(&mut alice, "SELECT count(*) FROM audit").await, "0");
    assert_eq!(
        one(&mut root, "SELECT count(*) FROM alice.audit").await,
        "0"
    );
    let all =
        |schema: &str| format!("SELECT string_agg(v::TEXT, ',' ORDER BY v) FROM {schema}.audit");
    // The superuser's table: the default schema's audit table.
    assert_eq!(one(&mut root, &all("public")).await, "1,2,3");
    // The owner's table: the owner's own schema comes first.
    assert_eq!(one(&mut root, &all("owner")).await, "1,2,3");
    // A trigger made now sits in the same catalog, whose rows all read.
    ok(
        &mut root,
        "CREATE TRIGGER t_more AFTER INSERT ON sales FOR EACH ROW INSERT INTO audit VALUES (0)",
    )
    .await;
    assert_eq!(
        one(&mut root, "SELECT count(*) FROM nusadb_triggers").await,
        "3"
    );
    ok(&mut root, "SELECT * FROM nusadb_triggers").await;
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

/// A temporary table the action writes when the trigger is made is not bound: another session's
/// temporary table of the name, while its maker is still connected, and the writer's own after a
/// restart, are never written. A table its table's owner makes later under the name is written by
/// each firing that finds it, and checked again at each: one another role makes there instead is
/// refused.
#[tokio::test]
async fn a_trigger_action_never_binds_a_temporary_table() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&wal).unwrap());
        let (mut root, root_task) = open_held(&engine, ROOT).await;
        for sql in [
            "CREATE ROLE alice LOGIN",
            "CREATE TABLE src (id INT)",
            "GRANT INSERT ON src TO alice",
            "CREATE TEMP TABLE tt (v INT)",
            "CREATE TRIGGER t_src AFTER INSERT ON src FOR EACH ROW INSERT INTO tt VALUES (NEW.id)",
        ] {
            ok(&mut root, sql).await;
        }
        let (mut alice, alice_task) = open_held(&engine, "alice").await;
        refused(&mut alice, "INSERT INTO src VALUES (1)", "42P01").await;
        assert_eq!(one(&mut root, "SELECT count(*) FROM tt").await, "0");
        drop((root, alice));
        root_task.await.unwrap().unwrap();
        alice_task.await.unwrap().unwrap();
    }
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&wal).unwrap());
    let mut alice = open(&engine, "alice").await;
    ok(&mut alice, "CREATE TEMP TABLE tt (v INT)").await;
    refused(&mut alice, "INSERT INTO src VALUES (2)", "42P01").await;
    assert_eq!(one(&mut alice, "SELECT count(*) FROM tt").await, "0");
    let mut root = open(&engine, ROOT).await;
    ok(&mut root, "CREATE TABLE public.tt (v INT)").await;
    ok(&mut root, "GRANT INSERT ON public.tt TO alice").await;
    // Made over no table but a temporary one, the trigger writes the table its table's owner made
    // once a firing finds it.
    ok(&mut alice, "INSERT INTO src VALUES (3)").await;
    assert_eq!(one(&mut root, "SELECT count(*) FROM public.tt").await, "1");
    assert_eq!(one(&mut alice, "SELECT count(*) FROM tt").await, "0");
    // Nothing is kept from that firing: the table drops, and one alice makes under the name is
    // refused at the next.
    ok(&mut root, "DROP TABLE public.tt").await;
    ok(&mut root, "GRANT CREATE ON SCHEMA public TO alice").await;
    ok(&mut alice, "CREATE TABLE public.tt (v INT)").await;
    let message = refusal(&mut alice, "INSERT INTO src VALUES (4)", "42501").await;
    assert!(
        message.contains("public.tt") && message.contains("alice"),
        "{message}"
    );
}

/// A trigger an earlier release made reads `"$user"` as its table owner's schema only when that
/// owner, or a superuser, owns it: a schema of the owner's name that a role with `CREATEDB` makes
/// is passed over, so the writer's rows never land in that role's table.
#[tokio::test]
async fn a_trigger_passes_over_a_schema_of_the_owners_name_another_role_owns() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    ok(&mut root, "ALTER ROLE alice CREATEDB").await;
    let mut alice = open(&engine, "alice").await;
    for sql in [
        "CREATE SCHEMA \"nusadb-root\"",
        "CREATE TABLE \"nusadb-root\".audit (v INT)",
        "INSERT INTO sales VALUES (7)",
    ] {
        ok(&mut alice, sql).await;
    }
    assert_eq!(
        one(&mut root, "SELECT count(*) FROM \"nusadb-root\".audit").await,
        "0"
    );
    assert_eq!(
        one(&mut root, "SELECT count(*) FROM public.audit WHERE v = 7").await,
        "1"
    );
}
