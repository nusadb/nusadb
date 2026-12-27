//! The body of a routine resolves its names as they were when the routine was made: its
//! unqualified tables, functions and sequences are bound to the schemas they resolved to then
//! (never a temporary one), and any other name of a routine body is looked up in the search path
//! kept with it. The search path and the temporary objects of the role that calls it, directly or
//! through a policy, a view, a materialized view, a trigger or another routine, never change what
//! it reads.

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
use wire_session::{Conn, Db, ROOT, next, ok, one, open, refusal, refused, run_as, send, session};

/// The tables, functions and grants the tests share, made by `root` under the default path, and a
/// schema `alice` that `alice` may create in, first on her default path.
async fn setup(db: &mut Db) {
    for sql in [
        "CREATE SCHEMA alice",
        "GRANT USAGE, CREATE ON SCHEMA alice TO alice",
        "CREATE TABLE flags (on_ BOOLEAN)",
        "INSERT INTO flags VALUES (false)",
        "GRANT SELECT ON flags TO alice",
        "CREATE FUNCTION allowed() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT (SELECT bool_or(on_) FROM flags) $$",
        "CREATE FUNCTION allowed_ns() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN RETURN (SELECT bool_or(on_) FROM flags); END $$",
        "CREATE TABLE secrets (id INT, body TEXT)",
        "INSERT INTO secrets VALUES (1, 's1'), (2, 's2')",
        "ALTER TABLE secrets ENABLE ROW LEVEL SECURITY",
        "GRANT SELECT, INSERT ON secrets TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
}

/// `alice` makes `alice.flags` holding `true`, ahead of `public.flags` on her path.
async fn shadow_flags(alice: &mut Conn) {
    ok(alice, "CREATE TABLE alice.flags (on_ BOOLEAN)").await;
    ok(alice, "INSERT INTO alice.flags VALUES (true)").await;
}

/// A policy calling a SQL function keeps hiding the rows after the reader makes a table of the
/// function's table name ahead of it on her path; so does a `WITH CHECK` policy for a write, and a
/// policy calling a NusaScript function.
#[tokio::test]
async fn a_policy_function_reads_what_it_was_made_over() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for sql in [
        "CREATE POLICY gate ON secrets FOR SELECT TO alice USING (allowed())",
        "CREATE POLICY add ON secrets FOR INSERT TO alice WITH CHECK (allowed_ns())",
    ] {
        ok(&mut db.root, sql).await;
    }
    let count = "SELECT count(*) FROM secrets";
    assert_eq!(one(&mut db.alice, count).await, "0");
    shadow_flags(&mut db.alice).await;
    assert_eq!(one(&mut db.alice, count).await, "0");
    refused(
        &mut db.alice,
        "INSERT INTO secrets VALUES (3, 's3')",
        "42501",
    )
    .await;
    // A temporary table of the name does not stand in for it either.
    ok(&mut db.alice, "DROP TABLE alice.flags").await;
    ok(&mut db.alice, "CREATE TEMP TABLE flags (on_ BOOLEAN)").await;
    ok(&mut db.alice, "INSERT INTO flags VALUES (true)").await;
    assert_eq!(one(&mut db.alice, count).await, "0");
    refused(
        &mut db.alice,
        "INSERT INTO secrets VALUES (3, 's3')",
        "42501",
    )
    .await;
    // The table it was made over decides.
    ok(&mut db.root, "UPDATE flags SET on_ = true").await;
    assert_eq!(one(&mut db.alice, count).await, "2");
    ok(&mut db.alice, "INSERT INTO secrets VALUES (3, 's3')").await;
}

/// A function's table, the function it calls and the sequence it advances stay the ones its
/// creation resolved, whatever the caller puts ahead of them; so does the type it casts to.
#[tokio::test]
async fn a_function_body_keeps_its_table_function_type_and_sequence() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for sql in [
        "CREATE TABLE prices (v INT)",
        "INSERT INTO prices VALUES (5)",
        "GRANT SELECT ON prices TO alice",
        "CREATE FUNCTION price() RETURNS INT LANGUAGE sql AS $$ SELECT (SELECT v FROM prices) $$",
        "CREATE FUNCTION helper() RETURNS TEXT LANGUAGE sql AS $$ SELECT 'public' $$",
        "CREATE FUNCTION calls_helper() RETURNS TEXT LANGUAGE sql AS $$ SELECT helper() $$",
        "CREATE TYPE mood AS ENUM ('ok', 'bad')",
        "CREATE FUNCTION mood_ok() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT CAST('ok' AS mood) IS NOT NULL $$",
        "CREATE SEQUENCE ids START 1",
        "GRANT USAGE ON SEQUENCE ids TO alice",
        "CREATE FUNCTION next_id() RETURNS BIGINT LANGUAGE sql AS $$ SELECT nextval('ids') $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    let alice = &mut db.alice;
    assert_eq!(one(alice, "SELECT price()").await, "5");
    assert_eq!(one(alice, "SELECT calls_helper()").await, "public");
    assert_eq!(one(alice, "SELECT mood_ok()").await, "true");
    assert_eq!(one(alice, "SELECT next_id()").await, "1");
    for sql in [
        "CREATE TABLE alice.prices (v INT)",
        "INSERT INTO alice.prices VALUES (999)",
        "CREATE FUNCTION alice.helper() RETURNS TEXT LANGUAGE sql AS $$ SELECT 'alice' $$",
        "CREATE SEQUENCE alice.ids START 1000",
        "CREATE TYPE alice.mood AS ENUM ('x')",
    ] {
        ok(alice, sql).await;
    }
    for search_path in ["alice, public", "\"$user\", public"] {
        ok(alice, &format!("SET search_path = {search_path}")).await;
        assert_eq!(one(alice, "SELECT price()").await, "5", "{search_path}");
        assert_eq!(
            one(alice, "SELECT calls_helper()").await,
            "public",
            "{search_path}"
        );
        assert_eq!(
            one(alice, "SELECT mood_ok()").await,
            "true",
            "{search_path}"
        );
    }
    assert_eq!(one(alice, "SELECT next_id()").await, "2");
    assert_eq!(one(alice, "SELECT nextval('ids')").await, "1000");
}

/// A body made under a path that does not start with the default schema reads the views of that
/// path, and its own common table expressions, recursive or not, as any query does.
#[tokio::test]
async fn a_body_reads_its_views_and_common_table_expressions() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for sql in [
        "CREATE SCHEMA app",
        "GRANT USAGE ON SCHEMA app TO alice",
        "CREATE TABLE app.base (v INT)",
        "INSERT INTO app.base VALUES (4)",
        "CREATE VIEW app.vbase AS SELECT v FROM app.base",
        "GRANT SELECT ON app.base, app.vbase TO alice",
        "SET search_path = app, public",
        "CREATE FUNCTION public.via_view() RETURNS INT LANGUAGE sql AS \
         $$ SELECT (SELECT v FROM vbase) $$",
        "CREATE FUNCTION public.via_cte() RETURNS INT LANGUAGE nusascript AS $$ BEGIN \
         DECLARE r INT; WITH base AS (SELECT v + 1 AS v FROM app.base) SELECT v INTO r FROM base; \
         RETURN r; END $$",
        "CREATE FUNCTION public.via_rec() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         DECLARE t BIGINT; WITH RECURSIVE base (n) AS \
         (SELECT 1 UNION ALL SELECT n + 1 FROM base WHERE n < 3) SELECT sum(n) INTO t FROM base; \
         RETURN t; END $$",
        "CREATE TABLE app.out (v INT)",
        "GRANT INSERT, SELECT ON app.out TO alice",
        "CREATE PROCEDURE public.via_proc() AS $$ \
         WITH base AS (SELECT v + 10 AS v FROM app.base) INSERT INTO out SELECT v FROM base $$",
        "RESET search_path",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE VIEW alice.vbase AS SELECT 99 AS v",
        "CREATE TABLE alice.base (v INT)",
        "CREATE TABLE alice.out (v INT)",
    ] {
        ok(&mut db.alice, sql).await;
    }
    for conn in [&mut db.root, &mut db.alice] {
        assert_eq!(one(conn, "SELECT via_view()").await, "4");
        assert_eq!(one(conn, "SELECT via_cte()").await, "5");
        assert_eq!(one(conn, "SELECT via_rec()").await, "6");
        ok(conn, "CALL via_proc()").await;
    }
    assert_eq!(
        one(&mut db.root, "SELECT string_agg(v::TEXT, ',') FROM app.out").await,
        "14,14"
    );
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM alice.out").await,
        "0"
    );
}

/// A function called from a view that runs with its owner's rights reads what the function was
/// made over, for any reader; so do a function a materialized view's refresh or its incremental
/// upkeep calls, and a trigger function.
#[tokio::test]
async fn every_call_site_reads_what_the_function_was_made_over() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for sql in [
        "CREATE VIEW v_allowed AS SELECT allowed() AS a",
        "GRANT SELECT ON v_allowed TO alice",
        "CREATE TABLE prices (v INT)",
        "INSERT INTO prices VALUES (5)",
        "GRANT SELECT ON prices TO alice",
        "CREATE FUNCTION price() RETURNS INT LANGUAGE sql AS $$ SELECT (SELECT v FROM prices) $$",
        "CREATE TABLE orders (id BIGINT, k TEXT)",
        "GRANT INSERT, SELECT ON orders TO alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT price() AS p",
        "CREATE TABLE audit (who TEXT)",
        "GRANT INSERT, SELECT ON audit TO alice",
        "CREATE FUNCTION note() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO audit VALUES ('noted'); RETURN NEW; END $$",
        "CREATE TRIGGER t_note AFTER INSERT ON orders FOR EACH ROW EXECUTE FUNCTION note()",
        "CREATE TABLE items (id INT)",
        "GRANT INSERT ON items TO alice",
        "CREATE FUNCTION lim() RETURNS INT LANGUAGE sql IMMUTABLE AS $$ SELECT 1 $$",
        "CREATE FUNCTION threshold() RETURNS INT LANGUAGE sql STABLE AS $$ SELECT lim() $$",
        "CREATE MATERIALIZED VIEW big WITH (incremental = true) AS \
         SELECT id FROM items WHERE id > threshold()",
    ] {
        ok(&mut db.root, sql).await;
    }
    shadow_flags(&mut db.alice).await;
    for sql in [
        "CREATE TABLE alice.prices (v INT)",
        "INSERT INTO alice.prices VALUES (999)",
        "CREATE TABLE alice.audit (who TEXT)",
        "CREATE FUNCTION alice.lim() RETURNS INT LANGUAGE sql IMMUTABLE AS $$ SELECT 100 $$",
    ] {
        ok(&mut db.alice, sql).await;
    }
    let alice = &mut db.alice;
    assert_eq!(one(alice, "SELECT a FROM v_allowed").await, "false");
    ok(alice, "INSERT INTO orders VALUES (1, 'x')").await;
    assert_eq!(one(alice, "SELECT count(*) FROM public.audit").await, "1");
    assert_eq!(one(alice, "SELECT count(*) FROM alice.audit").await, "0");
    ok(alice, "INSERT INTO items VALUES (50)").await;
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM big").await, "1");
    // The owner refreshing under a path that reaches `alice` first.
    ok(&mut db.root, "SET search_path = alice, public").await;
    ok(&mut db.root, "UPDATE public.prices SET v = 7").await;
    ok(&mut db.root, "REFRESH MATERIALIZED VIEW public.mv").await;
    assert_eq!(one(&mut db.root, "SELECT p FROM public.mv").await, "7");
}

/// A procedure's body writes where it was made to, whoever calls it; it can still work with a
/// temporary table of its caller, which it looks in after its path, whether the table was made
/// before the procedure, after it, or by another procedure.
#[tokio::test]
async fn a_procedure_body_resolves_through_its_path() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for sql in [
        "CREATE TABLE log (v TEXT)",
        "GRANT INSERT, SELECT ON log TO alice",
        "CREATE PROCEDURE note_it() LANGUAGE sql AS $$ INSERT INTO log VALUES ('noted') $$",
        "CREATE PROCEDURE scratch() LANGUAGE sql AS \
         $$BEGIN CREATE TEMP TABLE scratch_rows (v INT); INSERT INTO scratch_rows VALUES (1); END$$",
        "CREATE PROCEDURE more(OUT n INT) LANGUAGE sql AS \
         $$ INSERT INTO scratch_rows VALUES (2); SELECT count(*) FROM scratch_rows $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    let alice = &mut db.alice;
    ok(alice, "CREATE TABLE alice.log (v TEXT)").await;
    ok(alice, "CALL note_it()").await;
    assert_eq!(one(alice, "SELECT count(*) FROM public.log").await, "1");
    assert_eq!(one(alice, "SELECT count(*) FROM alice.log").await, "0");
    ok(alice, "CREATE TEMP TABLE log (v TEXT)").await;
    ok(alice, "CALL note_it()").await;
    assert_eq!(one(alice, "SELECT count(*) FROM public.log").await, "2");
    ok(alice, "CALL scratch()").await;
    assert_eq!(one(alice, "SELECT count(*) FROM scratch_rows").await, "1");
    ok(alice, "CALL more(NULL)").await;
    assert_eq!(one(alice, "SELECT count(*) FROM scratch_rows").await, "2");
    // Made before its caller's temporary table, or made again while one exists.
    let root = &mut db.root;
    for sql in [
        "CREATE PROCEDURE load_staging() LANGUAGE sql AS $$ INSERT INTO staging VALUES (9) $$",
        "CREATE TEMP TABLE staging (x INT)",
        "CALL load_staging()",
        "CREATE OR REPLACE PROCEDURE load_staging() LANGUAGE sql AS \
         $$ INSERT INTO staging VALUES (9) $$",
        "CALL load_staging()",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT count(*) FROM staging").await, "2");
}

/// A NusaScript function reads a temporary table its own call makes, whichever statement of the
/// body reads or writes it, and another call makes and reads it again.
#[tokio::test]
async fn a_function_reads_a_temporary_table_its_call_makes() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE FUNCTION mktemp() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         CREATE TEMP TABLE tt (x INT); INSERT INTO tt VALUES (1), (2); \
         UPDATE tt SET x = x + 1; RETURN (SELECT sum(x) FROM tt); END $$",
        "CREATE FUNCTION mkdrop() RETURNS BIGINT LANGUAGE nusascript AS $$ \
         BEGIN DECLARE n BIGINT; CREATE TEMP TABLE scratch (x INT); \
         INSERT INTO scratch VALUES (7); SELECT count(*) INTO n FROM scratch; \
         DROP TABLE scratch; RETURN n; END $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.root, "SELECT mktemp()").await, "5");
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM tt").await, "2");
    assert_eq!(one(&mut db.root, "SELECT mkdrop()").await, "1");
    assert_eq!(one(&mut db.root, "SELECT mkdrop()").await, "1");
}

/// A call writes nothing about a table its routine's record does not hold, in a read-only
/// transaction or not: after a restart the table drops, and a table another role makes under the
/// name is refused, while the owner's own table under it is read.
#[tokio::test]
async fn a_late_name_is_checked_at_every_call() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = durable_engine(dir.path());
        let (mut root, task) = open_held(&engine, ROOT).await;
        for sql in [
            "CREATE FUNCTION kept() RETURNS BIGINT LANGUAGE sql AS \
             $$ SELECT (SELECT count(*) FROM keptt) $$",
            "CREATE FUNCTION ro() RETURNS BIGINT LANGUAGE sql AS \
             $$ SELECT (SELECT count(*) FROM rot) $$",
            "CREATE TABLE keptt (v INT)",
            "CREATE TABLE rot (v INT)",
            "INSERT INTO keptt VALUES (1)",
        ] {
            ok(&mut root, sql).await;
        }
        assert_eq!(one(&mut root, "SELECT kept()").await, "1");
        ok(&mut root, "BEGIN READ ONLY").await;
        assert_eq!(one(&mut root, "SELECT ro()").await, "0");
        ok(&mut root, "COMMIT").await;
        drop(root);
        task.await.unwrap().unwrap();
    }
    let engine = durable_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    assert_eq!(one(&mut root, "SELECT kept()").await, "1");
    ok(&mut root, "DROP TABLE keptt").await;
    ok(&mut root, "DROP TABLE rot").await;
    let mut alice = {
        ok(&mut root, "CREATE ROLE alice LOGIN").await;
        ok(&mut root, "GRANT CREATE ON SCHEMA public TO alice").await;
        open(&engine, "alice").await
    };
    ok(&mut alice, "CREATE TABLE public.rot (v INT)").await;
    ok(&mut alice, "CREATE TABLE public.keptt (v INT)").await;
    refused(&mut root, "SELECT ro()", "42501").await;
    refused(&mut root, "SELECT kept()", "42501").await;
    ok(&mut alice, "DROP TABLE public.keptt").await;
    ok(&mut root, "CREATE TABLE keptt (v INT)").await;
    assert_eq!(one(&mut root, "SELECT kept()").await, "0");
}

/// A table the body was bound to holds up its drop, though another schema on the caller's or the
/// routine's path holds one of the name; `CREATE OR REPLACE` and `ALTER FUNCTION ... OWNER TO` bind
/// the body again, to what its names resolve to then, and what it no longer reads drops.
#[tokio::test]
async fn a_bound_table_holds_its_drop_and_a_replacement_binds_again() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (v INT)",
        "INSERT INTO app.t VALUES (1)",
        "SET search_path = app, public",
        "CREATE FUNCTION public.f() RETURNS INT LANGUAGE sql AS $$ SELECT (SELECT v FROM t) $$",
        "RESET search_path",
        "CREATE TABLE public.t (v INT)",
        "INSERT INTO public.t VALUES (2)",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT f()").await, "1");
    let message = refusal(root, "DROP TABLE app.t", "2BP01").await;
    assert!(message.contains("function f() reads it"), "{message}");
    refused(root, "DROP TABLE app.t CASCADE", "2BP01").await;
    ok(root, "SET search_path = public").await;
    assert_eq!(one(root, "SELECT f()").await, "1");
    ok(root, "RESET search_path").await;
    // Given away, it is bound again through the path it keeps, where `app.t` still comes first.
    ok(root, "ALTER FUNCTION f() OWNER TO owner").await;
    assert_eq!(one(root, "SELECT f()").await, "1");
    // Made again under the default path, it reads `public.t`, and `app.t` is free to go.
    ok(
        root,
        "CREATE OR REPLACE FUNCTION public.f() RETURNS INT LANGUAGE sql AS \
         $$ SELECT (SELECT v FROM t) $$",
    )
    .await;
    assert_eq!(one(root, "SELECT f()").await, "2");
    ok(root, "DROP TABLE app.t").await;
    assert_eq!(one(root, "SELECT f()").await, "2");
    refused(root, "DROP TABLE public.t", "2BP01").await;
}

/// A statement calling a function gives every role the function's answer, run again in one
/// session, by another session, after `SET ROLE`, and as a prepared statement.
#[tokio::test]
async fn cached_and_prepared_plans_answer_alike_for_every_role() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    let call = "SELECT allowed()";
    for extended in [false, true] {
        for _ in 0..2 {
            assert_eq!(
                run_as(&mut db.root, call, extended).await.unwrap()[0][0].as_deref(),
                Some("false")
            );
        }
    }
    shadow_flags(&mut db.alice).await;
    for extended in [false, true] {
        for _ in 0..2 {
            assert_eq!(
                run_as(&mut db.alice, call, extended).await.unwrap()[0][0].as_deref(),
                Some("false")
            );
        }
    }
    let mut again = session(&db, "alice").await;
    assert_eq!(one(&mut again, call).await, "false");
    for sql in [
        "GRANT alice TO owner",
        "GRANT USAGE ON SCHEMA alice TO owner",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.owner, "SET ROLE alice").await;
    ok(&mut db.owner, "SET search_path = alice, public").await;
    for extended in [false, true] {
        assert_eq!(
            run_as(&mut db.owner, call, extended).await.unwrap()[0][0].as_deref(),
            Some("false")
        );
    }
}

/// A copy of the fixture's log in `dir`, opened as a server opens a database.
///
/// The fixture `routines_from_an_earlier_release.wal` is the log of a database an earlier release
/// wrote, whose routines keep no record of the names their bodies resolve:
///
/// - roles `owner` and `alice`, schemas `owner` (where `owner` and `alice` hold `USAGE`) and
///   `alice` (where `alice` holds `USAGE` and `CREATE`);
/// - `flags (on_ BOOLEAN)` holding `false`, readable by `alice`; the SQL function `allowed()`,
///   `SELECT (SELECT bool_or(on_) FROM flags)`, and the NusaScript function `allowed_ns()`, which
///   returns the same;
/// - `secrets (id INT, body TEXT)` holding two rows, with row-level security on and the policy
///   `gate` (`FOR SELECT TO alice USING (allowed())`), readable by `alice`;
/// - `log (v TEXT)`, which `alice` may read and write, and the procedure `note_it()`, `INSERT
///   INTO log VALUES ('noted')`;
/// - `owner.marks` holding `'owner'` and `public.marks` holding `'public'`, both readable by
///   `owner` and `alice`, and `public.whose_marks()`, `SELECT (SELECT v FROM marks)`, made by
///   `owner`, whose path then reached `owner.marks`.
fn legacy_engine(dir: &Path) -> Arc<dyn StorageEngine> {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/routines_from_an_earlier_release.wal"),
        &wal,
    )
    .expect("copy the fixture");
    let engine: Arc<dyn StorageEngine> =
        Arc::new(BtreeEngine::open(&wal).expect("open the engine"));
    nusadb_sql::record_legacy_routines(&*engine).expect("record the routines");
    engine
}

/// A routine an earlier release made resolves its names as if made under the default path, with
/// its owner as `$user`: the caller's path and tables play no part.
#[tokio::test]
async fn a_routine_an_earlier_release_made_resolves_through_the_default_path() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    let mut alice = open(&engine, "alice").await;
    let count = "SELECT count(*) FROM secrets";
    assert_eq!(one(&mut alice, count).await, "0");
    shadow_flags(&mut alice).await;
    ok(&mut alice, "CREATE TABLE alice.log (v TEXT)").await;
    ok(&mut alice, "CREATE TABLE alice.marks (v TEXT)").await;
    ok(&mut alice, "INSERT INTO alice.marks VALUES ('alice')").await;
    for search_path in ["\"$user\", public", "alice, public"] {
        ok(&mut alice, &format!("SET search_path = {search_path}")).await;
        assert_eq!(one(&mut alice, count).await, "0", "{search_path}");
        assert_eq!(one(&mut alice, "SELECT allowed()").await, "false");
        assert_eq!(one(&mut alice, "SELECT allowed_ns()").await, "false");
        assert_eq!(one(&mut alice, "SELECT whose_marks()").await, "owner");
    }
    ok(&mut alice, "CALL note_it()").await;
    assert_eq!(
        one(&mut alice, "SELECT count(*) FROM public.log").await,
        "1"
    );
    assert_eq!(one(&mut alice, "SELECT count(*) FROM alice.log").await, "0");
    // `$user` is the routine's owner, not the caller.
    assert_eq!(one(&mut root, "SELECT whose_marks()").await, "owner");
    ok(&mut root, "SET search_path = alice, public").await;
    assert_eq!(one(&mut root, "SELECT whose_marks()").await, "owner");
}

/// A routine an earlier release made names its types as if made under the default path read for
/// its owner: a type the caller makes in a schema of her own, or puts first on her path, plays no
/// part. As the database opens the routine is bound to the type its name found then, so a type of
/// the name made later earlier on that path, here in the schema called after the owner, plays no
/// part either, as for a routine made now.
#[tokio::test]
async fn a_routine_an_earlier_release_made_names_types_through_the_default_path() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    let mut alice = open(&engine, "alice").await;
    assert_eq!(one(&mut alice, "SELECT low_first()").await, "true");
    ok(&mut alice, "CREATE TYPE alice.lvl AS ENUM ('high', 'low')").await;
    for search_path in ["\"$user\", public", "alice, public"] {
        ok(&mut alice, &format!("SET search_path = {search_path}")).await;
        assert_eq!(
            one(&mut alice, "SELECT 'low'::lvl < 'high'::lvl").await,
            "false",
            "{search_path}"
        );
        assert_eq!(
            one(&mut alice, "SELECT low_first()").await,
            "true",
            "{search_path}"
        );
    }
    ok(&mut root, "CREATE TYPE owner.lvl AS ENUM ('high', 'low')").await;
    assert_eq!(one(&mut alice, "SELECT low_first()").await, "true");
}

/// The record a routine keeps follows the declared columns of its catalog row, so a query of the
/// catalog reads every row, on a new database and on one an earlier release wrote alike.
#[tokio::test]
async fn the_routine_catalogs_read_whole_with_their_records() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::new().await;
    let legacy = legacy_engine(dir.path());
    let mut old = open(&legacy, ROOT).await;
    for conn in [&mut db.root, &mut old] {
        for sql in [
            "CREATE FUNCTION fresh() RETURNS INT LANGUAGE sql AS $$ SELECT 1 $$",
            "CREATE TABLE IF NOT EXISTS log (v TEXT)",
            "CREATE PROCEDURE fresh_p() AS $$ INSERT INTO log VALUES ('x') $$",
        ] {
            ok(conn, sql).await;
        }
        assert_eq!(
            one(
                conn,
                "SELECT count(*) FROM nusadb_functions WHERE name = 'fresh'"
            )
            .await,
            "1"
        );
        assert_eq!(
            one(
                conn,
                "SELECT count(*) FROM nusadb_procedures WHERE name = 'fresh_p'"
            )
            .await,
            "1"
        );
        ok(conn, "SELECT * FROM nusadb_functions").await;
        ok(conn, "SELECT * FROM nusadb_procedures").await;
    }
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

/// A durable engine over `dir`, made or opened again.
fn durable_engine(dir: &Path) -> Arc<dyn StorageEngine> {
    Arc::new(BtreeEngine::open(dir.join("btree.wal")).expect("open the engine"))
}

/// A temporary table the body reads when the routine is made is not bound: a temporary schema's
/// name is another session's once this one ends, or the server restarts. A session calling the
/// function reads its own temporary table of the name, never another session's; a view calling it
/// for that session reads it only when the session runs as the function's owner or as a superuser,
/// as the session's table would otherwise decide what the view returns. A table of the name made
/// later by a superuser in a schema the function keeps is read by the calls that find it.
#[tokio::test]
async fn a_body_never_binds_a_temporary_table() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = durable_engine(dir.path());
        let (mut root, root_task) = open_held(&engine, ROOT).await;
        for sql in [
            "CREATE ROLE alice LOGIN",
            "CREATE TEMP TABLE tt (v TEXT)",
            "INSERT INTO tt VALUES ('root-temp')",
            "CREATE FUNCTION readtt() RETURNS TEXT LANGUAGE sql AS $$ SELECT (SELECT v FROM tt) $$",
            "CREATE FUNCTION readtt_ns() RETURNS TEXT LANGUAGE nusascript AS \
             $$ BEGIN RETURN (SELECT v FROM tt); END $$",
            "CREATE VIEW vtt AS SELECT readtt() AS v, readtt_ns() AS w",
            "GRANT SELECT ON vtt TO alice",
        ] {
            ok(&mut root, sql).await;
        }
        let (mut alice, alice_task) = open_held(&engine, "alice").await;
        refused(&mut alice, "SELECT readtt()", "42P01").await;
        ok(&mut alice, "CREATE TEMP TABLE tt (v TEXT)").await;
        ok(&mut alice, "INSERT INTO tt VALUES ('alice-temp')").await;
        assert_eq!(one(&mut alice, "SELECT readtt()").await, "alice-temp");
        assert_eq!(one(&mut alice, "SELECT readtt_ns()").await, "alice-temp");
        refused(&mut alice, "SELECT v FROM vtt", "42P01").await;
        assert_eq!(one(&mut root, "SELECT w FROM vtt").await, "root-temp");
        assert_eq!(one(&mut root, "SELECT readtt()").await, "root-temp");
        assert_eq!(one(&mut root, "SELECT readtt_ns()").await, "root-temp");
        drop((root, alice));
        root_task.await.unwrap().unwrap();
        alice_task.await.unwrap().unwrap();
    }
    let engine = durable_engine(dir.path());
    let mut alice = open(&engine, "alice").await;
    ok(&mut alice, "CREATE TEMP TABLE tt (v TEXT)").await;
    ok(&mut alice, "INSERT INTO tt VALUES ('alice-temp')").await;
    assert_eq!(one(&mut alice, "SELECT readtt()").await, "alice-temp");
    refused(&mut alice, "SELECT w FROM vtt", "42P01").await;
    let mut root = open(&engine, ROOT).await;
    ok(&mut root, "CREATE TABLE public.tt (v TEXT)").await;
    ok(&mut root, "INSERT INTO public.tt VALUES ('public')").await;
    ok(&mut root, "GRANT SELECT ON public.tt TO alice").await;
    assert_eq!(one(&mut alice, "SELECT readtt()").await, "public");
    assert_eq!(one(&mut root, "SELECT readtt_ns()").await, "public");
}

/// A routine an earlier release made reads `"$user"` as its owner's schema only when the owner, or
/// a superuser, owns that schema: one a role with `CREATEDB` makes under the owner's name later is
/// passed over. A routine made now does not keep such a schema either, and one made before a
/// schema of its owner's name exists never reaches it.
#[tokio::test]
async fn a_schema_named_after_the_owner_that_another_role_owns_is_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    ok(&mut root, "ALTER ROLE alice CREATEDB").await;
    let mut alice = open(&engine, "alice").await;
    for sql in [
        "CREATE SCHEMA \"nusadb-root\"",
        "CREATE TABLE \"nusadb-root\".flags (on_ BOOLEAN)",
        "INSERT INTO \"nusadb-root\".flags VALUES (true)",
        "GRANT USAGE ON SCHEMA \"nusadb-root\" TO owner",
        "GRANT SELECT ON \"nusadb-root\".flags TO owner",
    ] {
        ok(&mut alice, sql).await;
    }
    let count = "SELECT count(*) FROM secrets";
    assert_eq!(one(&mut alice, count).await, "0");
    assert_eq!(one(&mut alice, "SELECT allowed()").await, "false");
    assert_eq!(one(&mut alice, "SELECT allowed_ns()").await, "false");
    assert_eq!(one(&mut root, "SELECT allowed()").await, "false");
    // The superuser's own session sees the schema through `"$user"`; a function made in it now
    // does not keep it.
    assert_eq!(
        one(&mut root, "SELECT (SELECT bool_or(on_) FROM flags)").await,
        "true"
    );
    ok(
        &mut root,
        "CREATE FUNCTION public.allowed_now() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT (SELECT bool_or(on_) FROM flags) $$",
    )
    .await;
    assert_eq!(one(&mut root, "SELECT allowed_now()").await, "false");
    assert_eq!(one(&mut alice, "SELECT allowed_now()").await, "false");
    // The same for a schema made after the routine.
    let mut db = Db::new().await;
    setup(&mut db).await;
    ok(&mut db.root, "ALTER ROLE alice CREATEDB").await;
    ok(
        &mut db.root,
        "CREATE POLICY gate ON secrets FOR SELECT TO alice USING (allowed())",
    )
    .await;
    for sql in [
        "CREATE SCHEMA \"nusadb-root\"",
        "CREATE TABLE \"nusadb-root\".flags (on_ BOOLEAN)",
        "INSERT INTO \"nusadb-root\".flags VALUES (true)",
    ] {
        ok(&mut db.alice, sql).await;
    }
    assert_eq!(one(&mut db.alice, count).await, "0");
    assert_eq!(one(&mut db.alice, "SELECT allowed_ns()").await, "false");
}

/// A NusaScript body binds the tables it reads when it is made, as a SQL function's body does: the
/// tables hold up their drop, and a table of the name in another schema of the path it keeps, even
/// the default schema, where every role may create, is never read. A procedure's body does the
/// same.
#[tokio::test]
async fn a_nusascript_body_holds_the_tables_it_was_made_over() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.gate (on_ BOOLEAN)",
        "INSERT INTO app.gate VALUES (false)",
        "CREATE TABLE app.log (v TEXT)",
        "GRANT USAGE ON SCHEMA app TO alice",
        "GRANT SELECT ON app.gate TO alice",
        "GRANT SELECT, INSERT ON app.log TO alice",
        "SET search_path = app, public",
        "CREATE FUNCTION public.open_gate() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN RETURN (SELECT bool_or(on_) FROM gate); END $$",
        "CREATE PROCEDURE public.note() LANGUAGE sql AS \
         $$ BEGIN INSERT INTO log VALUES ('noted'); END $$",
        "RESET search_path",
        "CREATE POLICY gate ON secrets FOR SELECT TO alice USING (open_gate())",
    ] {
        ok(root, sql).await;
    }
    let alice = &mut db.alice;
    assert_eq!(one(alice, "SELECT count(*) FROM secrets").await, "0");
    ok(alice, "CREATE TABLE public.gate (on_ BOOLEAN)").await;
    ok(alice, "INSERT INTO public.gate VALUES (true)").await;
    ok(alice, "CREATE TABLE public.log (v TEXT)").await;
    let message = refusal(&mut db.root, "DROP TABLE app.gate", "2BP01").await;
    assert!(
        message.contains("function open_gate() reads it"),
        "{message}"
    );
    let message = refusal(&mut db.root, "DROP TABLE app.log", "2BP01").await;
    assert!(message.contains("procedure note() reads it"), "{message}");
    let alice = &mut db.alice;
    assert_eq!(one(alice, "SELECT count(*) FROM secrets").await, "0");
    ok(alice, "CALL note()").await;
    assert_eq!(one(alice, "SELECT count(*) FROM public.log").await, "0");
    assert_eq!(one(alice, "SELECT count(*) FROM app.log").await, "1");
}

/// Inside a routine body, `current_schema()` and `current_setting('search_path')` report the path
/// the body resolves its names through, where an unqualified `CREATE` in it creates, not the
/// caller's.
#[tokio::test]
async fn a_body_reports_the_path_it_keeps() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "GRANT USAGE ON SCHEMA app TO alice",
        "SET search_path = app, public",
        "CREATE FUNCTION public.where_sql() RETURNS TEXT LANGUAGE sql AS \
         $$ SELECT current_schema() || '|' || current_setting('search_path') $$",
        "CREATE FUNCTION public.where_ns() RETURNS TEXT LANGUAGE nusascript AS \
         $$ BEGIN RETURN current_schema() || '|' || current_setting('search_path'); END $$",
        "RESET search_path",
    ] {
        ok(root, sql).await;
    }
    for conn in [&mut db.root, &mut db.alice] {
        ok(conn, "SET search_path = alice, public").await;
        assert_eq!(one(conn, "SELECT where_sql()").await, "app|app, public");
        assert_eq!(one(conn, "SELECT where_ns()").await, "app|app, public");
        assert_eq!(one(conn, "SELECT current_schema()").await, "alice");
    }
}
