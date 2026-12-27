//! Every table a routine body or a trigger action names is bound when it is made, whatever comes
//! before it in the statement: a parameter, a declared variable, a loop variable, a
//! `SELECT ... INTO` target, a name it assigns to, a field of `NEW` or `OLD`, a trigger variable,
//! or a statement of an exception handler. A name that resolves to nothing then is bound at the
//! first call that finds an object its owner may vouch for (one its owner or a superuser owns, or
//! one in a schema its owner owns), and refused with `42501` when another role's object answers
//! it; the binding is kept, so later calls read the same object and a drop of it is refused.
//!
//! The fixture `earlier_release_scoped_names.wal` is the log of a data directory the release
//! before this one wrote, with the roles `bob`, `carol` and `mallory`, and:
//!
//! - `pgate(p)` (NusaScript) returning `p > 0 AND` whether `gatep` holds an open row, called by the
//!   policy `pb` of `secb`, which holds two rows readable by `bob`; `dgate()` reading `gated` after
//!   a declared variable; and the trigger function `tf()` reading `gonet` after `NEW.v`, run
//!   before each insert into `src` (which `bob` may insert into) and writing into `sink`. The
//!   tables `gatep`, `gated` and `gonet` were dropped at the end;
//! - `mkwork()` (NusaScript) making `workt` if it is missing and counting its rows; `workt` was
//!   dropped at the end;
//! - `app.cfg` holding the row `('real', 'app')`, readable and writable by `bob`, and the
//!   superuser's `getcfg()` (SQL) and `putcfg(x)` (NusaScript) reading and writing `cfg`
//!   unqualified, granted to `bob`; at the end `mallory` made `public.cfg` holding
//!   `('evil', 'mallory')`, readable and writable by every role;
//! - the superuser's `getok()` reading its own `okt` (`'root'`), and `carol`'s `getcarol()`
//!   reading her own `carolt` (`'carol'`), both unqualified;
//! - the table `"tab<TAB>x"` with the column `"c<LF>d"` holding `1`, and the schema `"s<SOH>"`
//!   with `t (v)` holding `7`.
//!
//! The fixture `earlier_release_owner_layouts.wal` is the log of another data directory that
//! release wrote, with the roles `app`, `migrator`, `reader` and `mallory`, and:
//!
//! - `app`'s `orders (id, amt)` holding `(1, 10), (2, 20)`, read unqualified by the superuser's
//!   `root_total()` (SQL) and `root_total_ns()` (NusaScript);
//! - `migrator`'s `items` holding one row, read unqualified by `app`'s `app_items()`;
//! - the superuser's `audit` and `migrator`'s `mlog`, both insertable by every role, written by the
//!   trigger actions `pay_audit` on `app`'s `pay` and `pay2_log` on `app`'s `pay2`, each inserting
//!   `NEW.id`; each table took one row;
//! - the superuser's `lv()` and `lm()` (NusaScript), making a view and a materialized view over
//!   `lx1` and `lx3` and counting their rows, and `lq()` (SQL) counting `public.lx2`; none of the
//!   three tables exists.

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
use wire_session::{Conn, Db, ok, one, open, open_as_the_server_does, refusal, refused};

/// The engine over a copy of the fixture `name` in `dir`, opened as the server opens it, with the
/// lines it logged.
fn earlier(dir: &Path, name: &str) -> (Arc<dyn StorageEngine>, Vec<String>) {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
        &wal,
    )
    .expect("copy the fixture");
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&wal).expect("open"));
    let lines = open_as_the_server_does(&*engine);
    (engine, lines)
}

/// [`earlier`] over `earlier_release_scoped_names.wal`.
fn earlier_engine(dir: &Path) -> (Arc<dyn StorageEngine>, Vec<String>) {
    earlier(dir, "earlier_release_scoped_names.wal")
}

/// Connect as `user` to `engine` at protocol minor 3, which receives the notices a statement raises.
async fn open_with_notices(engine: &Arc<dyn StorageEngine>, user: &str) -> Conn {
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(nusadb_wire::handle_client(server, Arc::clone(engine)));
    let mut conn = nusadb_wire::Connection::new(client);
    wire_session::send(
        &mut conn,
        nusadb_wire::FrontendMessage::Startup {
            major: 1,
            minor: 3,
            user: user.to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    while !matches!(
        wire_session::next(&mut conn).await,
        nusadb_wire::BackendMessage::ReadyForQuery(_)
    ) {}
    conn
}

/// Run `sql`, which must succeed, and return the notices it raised.
async fn notices(conn: &mut Conn, sql: &str) -> Vec<String> {
    wire_session::send(
        conn,
        nusadb_wire::FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut raised = Vec::new();
    loop {
        match wire_session::next(conn).await {
            nusadb_wire::BackendMessage::NoticeResponse { message, .. } => raised.push(message),
            nusadb_wire::BackendMessage::Error { message, .. } => panic!("`{sql}`: {message}"),
            nusadb_wire::BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    raised
}

/// A table named after a name the routine scopes itself is bound all the same: dropping it is
/// refused while the routine reads it, so no table made later under the name can answer it.
#[tokio::test]
async fn a_table_after_a_name_the_routine_scopes_is_bound() {
    let mut db = Db::new().await;
    let made = [
        (
            "t_param",
            "CREATE FUNCTION f_param(p INT) RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
             RETURN p > 0 AND coalesce((SELECT bool_or(open) FROM t_param), false); END $$",
        ),
        (
            "t_sql",
            "CREATE FUNCTION f_sql(p INT) RETURNS BOOLEAN LANGUAGE sql AS \
             $$ SELECT p > 0 AND coalesce((SELECT bool_or(open) FROM t_sql), false) $$",
        ),
        (
            "t_decl",
            "CREATE FUNCTION f_decl() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
             DECLARE n INT DEFAULT 1; RETURN n > 0 AND EXISTS (SELECT 1 FROM t_decl); END $$",
        ),
        (
            "t_loop",
            "CREATE FUNCTION f_loop() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
             FOR i IN 1 TO 2 LOOP IF i > 0 AND EXISTS (SELECT 1 FROM t_loop) THEN RETURN true; \
             END IF; END LOOP; RETURN false; END $$",
        ),
        (
            "t_into",
            "CREATE FUNCTION f_into() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
             DECLARE r INT; SELECT 1 INTO r; RETURN r > 0 AND EXISTS (SELECT 1 FROM t_into); END $$",
        ),
        (
            "t_set",
            "CREATE FUNCTION f_set() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
             DECLARE s INT; SET s = 2; RETURN s > 0 AND EXISTS (SELECT 1 FROM t_set); END $$",
        ),
        (
            "t_handler",
            "CREATE FUNCTION f_handler(p INT) RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
             RETURN 1 / 0 > 0; EXCEPTION WHEN OTHERS THEN \
             RETURN p > 0 AND EXISTS (SELECT 1 FROM t_handler); END $$",
        ),
        (
            "t_proc",
            "CREATE PROCEDURE p_proc(v INT) AS $$ BEGIN \
             INSERT INTO t_proc SELECT v WHERE v > 0 AND EXISTS (SELECT 1 FROM t_proc); END $$",
        ),
        (
            "t_new",
            "CREATE FUNCTION f_new() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN \
             IF NEW.v > 0 AND TG_OP = 'INSERT' AND EXISTS (SELECT 1 FROM t_new) THEN \
             INSERT INTO t_new VALUES (NEW.v); END IF; RETURN NEW; END $$",
        ),
    ];
    for (table, routine) in made {
        ok(
            &mut db.root,
            &format!("CREATE TABLE {table} (v INT, open BOOLEAN)"),
        )
        .await;
        ok(&mut db.root, routine).await;
        let message = refusal(&mut db.root, &format!("DROP TABLE {table}"), "2BP01").await;
        assert!(message.contains(table), "{table}: {message}");
        refused(
            &mut db.root,
            &format!("DROP TABLE {table} CASCADE"),
            "2BP01",
        )
        .await;
    }
    // A trigger action reading a table after a field of `NEW`.
    for sql in [
        "CREATE TABLE src (v INT)",
        "CREATE TABLE sink (v INT)",
        "CREATE TABLE t_act (v INT)",
        "CREATE TRIGGER src_t AFTER INSERT ON src FOR EACH ROW \
         INSERT INTO sink SELECT NEW.v WHERE NEW.v > 0 AND EXISTS (SELECT 1 FROM t_act)",
    ] {
        ok(&mut db.root, sql).await;
    }
    refused(&mut db.root, "DROP TABLE t_act", "2BP01").await;
}

/// The policy case: a gate function reading its table after its parameter keeps the table from
/// being dropped, so no table another role makes under the name later opens the gate.
#[tokio::test]
async fn a_policy_gate_reading_its_table_after_a_parameter_keeps_it() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE gatep (open BOOLEAN)",
        "INSERT INTO gatep VALUES (false)",
        "GRANT SELECT ON gatep TO alice",
        "CREATE FUNCTION pgate(p INT) RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
         RETURN p > 0 AND coalesce((SELECT bool_or(open) FROM gatep), false); END $$",
        "CREATE TABLE secb (v INT)",
        "INSERT INTO secb VALUES (1), (2)",
        "ALTER TABLE secb ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY pb ON secb FOR SELECT USING (pgate(1))",
        "GRANT SELECT ON secb TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM secb").await, "0");
    refused(&mut db.root, "DROP TABLE gatep", "2BP01").await;
    refused(&mut db.root, "DROP TABLE gatep CASCADE", "2BP01").await;
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM secb").await, "0");
}

/// A routine or trigger made before its table, as a dump writes functions first, works once the
/// table exists, made by its owner or a superuser, in the same transaction or later; `CREATE` says
/// which names are not bound yet. The first call binds the table, which then holds up its drop.
#[tokio::test]
async fn a_routine_made_before_its_table_binds_it_at_the_first_call() {
    let mut db = Db::new().await;
    let mut noticed = open_with_notices(&db.engine, wire_session::ROOT).await;
    let raised = notices(
        &mut noticed,
        "CREATE FUNCTION later() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT count(*) FROM latert) $$",
    )
    .await;
    assert!(
        raised
            .iter()
            .any(|n| n.contains("function later()") && n.contains("table latert")),
        "{raised:?}"
    );
    for sql in [
        "CREATE FUNCTION later_ns(p INT) RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         RETURN p + (SELECT count(*) FROM latert); END $$",
        "GRANT EXECUTE ON FUNCTION later() TO alice",
        "CREATE FUNCTION mkwork() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         CREATE TABLE IF NOT EXISTS workt (x INT); INSERT INTO workt VALUES (1); \
         RETURN (SELECT count(*) FROM workt); END $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    let message = refusal(&mut db.root, "SELECT later()", "42P01").await;
    assert!(message.contains("latert"), "{message}");
    assert_eq!(one(&mut db.root, "SELECT mkwork()").await, "1");
    ok(&mut db.root, "CREATE TABLE latert (v INT)").await;
    ok(&mut db.root, "INSERT INTO latert VALUES (1), (2), (3)").await;
    ok(&mut db.root, "GRANT SELECT ON latert TO alice").await;
    assert_eq!(one(&mut db.alice, "SELECT later()").await, "3");
    assert_eq!(one(&mut db.root, "SELECT later_ns(1)").await, "4");
    let message = refusal(&mut db.root, "DROP TABLE latert", "2BP01").await;
    assert!(message.contains("later"), "{message}");
    // A function and its table made in one transaction, in either order.
    for sql in [
        "BEGIN",
        "CREATE FUNCTION early_tx() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT count(*) FROM later_tx) $$",
        "CREATE TABLE later_tx (v INT)",
        "INSERT INTO later_tx VALUES (7)",
        "COMMIT",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.root, "SELECT early_tx()").await, "1");
    // A dump: functions, a trigger function writing a table made after it, then the tables and
    // the trigger, in one transaction.
    for sql in [
        "BEGIN",
        "CREATE OR REPLACE FUNCTION public.items_total() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT sum(qty) FROM order_items) $$",
        "CREATE OR REPLACE FUNCTION public.audit_orders() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO audit (order_id) VALUES (NEW.id); RETURN NEW; END $$",
        "CREATE TABLE public.orders (id INT PRIMARY KEY)",
        "CREATE TABLE public.order_items (order_id INT, qty INT)",
        "CREATE TABLE public.audit (order_id INT)",
        "CREATE TRIGGER orders_audit AFTER INSERT ON public.orders FOR EACH ROW \
         EXECUTE FUNCTION audit_orders()",
        "INSERT INTO public.order_items VALUES (1, 2), (1, 3)",
        "INSERT INTO public.orders VALUES (1)",
        "COMMIT",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.root, "SELECT items_total()").await, "5");
    ok(&mut db.root, "INSERT INTO orders VALUES (2)").await;
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM audit").await, "2");
    // A trigger action made before the table it writes.
    for sql in [
        "CREATE TABLE src (v INT)",
        "CREATE TRIGGER src_t AFTER INSERT ON src FOR EACH ROW INSERT INTO sinkt VALUES (NEW.v)",
        "CREATE TABLE sinkt (v INT)",
        "INSERT INTO src VALUES (9)",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM sinkt").await, "1");
    let frozen = ok(
        &mut db.root,
        "SELECT routine_name FROM information_schema.nusadb_frozen_routines",
    )
    .await;
    assert!(frozen.is_empty(), "{frozen:?}");
}

/// A name a routine or trigger reads that resolves to nothing when it is made, by an unqualified
/// or a qualified name, as a table, a view a body makes over it, or a function, is never bound to
/// an object another role makes under it: each call is refused with `42501`, naming the routine
/// and the object, until the object is one its owner may vouch for.
#[tokio::test]
async fn a_late_name_is_not_bound_to_another_roles_object() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE secrets (v TEXT)",
        "INSERT INTO secrets VALUES ('s1'), ('s2')",
        "GRANT SELECT ON secrets TO alice",
        "ALTER TABLE secrets ENABLE ROW LEVEL SECURITY",
        "CREATE FUNCTION gate() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN RETURN coalesce(check_flag(), false); END $$",
        "CREATE POLICY p ON secrets FOR SELECT USING (gate())",
        "CREATE FUNCTION v60() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT count(*) FROM public.x60) $$",
        "CREATE FUNCTION v61() RETURNS BIGINT LANGUAGE nusascript AS \
         $$ BEGIN RETURN (SELECT count(*) FROM public.x61); END $$",
        "CREATE FUNCTION v40() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         CREATE MATERIALIZED VIEW m40 AS SELECT * FROM x40; RETURN (SELECT count(*) FROM m40); \
         END $$",
        "CREATE FUNCTION v44() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         CREATE VIEW v44v AS SELECT s FROM x44; \
         RETURN (SELECT count(*) FROM v44v WHERE s = 'open'); END $$",
        "CREATE FUNCTION sep() RETURNS TEXT LANGUAGE sql AS \
         $$ SELECT (SELECT string_agg(v, (SELECT s FROM sepcfg LIMIT 1)) FROM secrets) $$",
        "CREATE TABLE src (v INT)",
        "GRANT INSERT ON src TO alice",
        "CREATE TRIGGER src_t AFTER INSERT ON src FOR EACH ROW INSERT INTO sinkt VALUES (NEW.v)",
    ] {
        ok(&mut db.root, sql).await;
    }
    refused(&mut db.alice, "SELECT count(*) FROM secrets", "42883").await;
    for sql in [
        "CREATE FUNCTION public.check_flag() RETURNS BOOLEAN LANGUAGE sql AS $$ SELECT true $$",
        "CREATE TABLE public.x60 (a INT)",
        "CREATE TABLE public.x61 (a INT)",
        "CREATE TABLE public.x40 (a INT)",
        "CREATE TABLE public.x44 (s TEXT)",
        "INSERT INTO public.x44 VALUES ('open')",
        "CREATE TABLE public.sepcfg (s TEXT)",
        "CREATE TABLE public.sinkt (v INT)",
        "GRANT SELECT ON public.x60, public.x61, public.x40, public.x44, public.sepcfg TO PUBLIC",
        "GRANT INSERT ON public.sinkt TO PUBLIC",
    ] {
        ok(&mut db.alice, sql).await;
    }
    let message = refusal(&mut db.alice, "SELECT count(*) FROM secrets", "42501").await;
    assert!(
        message.contains("function gate()") && message.contains("public.check_flag()"),
        "{message}"
    );
    for (call, object) in [
        ("SELECT v60()", "public.x60"),
        ("SELECT v61()", "public.x61"),
        ("SELECT v40()", "public.x40"),
        ("SELECT v44()", "public.x44"),
        ("SELECT sep()", "public.sepcfg"),
        ("INSERT INTO src VALUES (1)", "public.sinkt"),
    ] {
        let message = refusal(&mut db.root, call, "42501").await;
        assert!(
            message.contains(object) && message.contains("alice"),
            "{call}: {message}"
        );
    }
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM public.sinkt").await,
        "0"
    );
    // Once the superuser's own objects answer the names, the calls bind them.
    for sql in [
        "DROP FUNCTION public.check_flag()",
        "DROP TABLE public.x60",
        "DROP TABLE public.sinkt",
    ] {
        ok(&mut db.alice, sql).await;
    }
    for sql in [
        "CREATE FUNCTION public.check_flag() RETURNS BOOLEAN LANGUAGE sql AS $$ SELECT false $$",
        "CREATE TABLE public.x60 (a INT)",
        "INSERT INTO public.x60 VALUES (1)",
        "CREATE TABLE public.sinkt (v INT)",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM secrets").await,
        "0"
    );
    assert_eq!(one(&mut db.root, "SELECT v60()").await, "1");
    ok(&mut db.root, "INSERT INTO src VALUES (2)").await;
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM sinkt").await, "1");
    refused(&mut db.root, "DROP TABLE public.x60", "2BP01").await;
}

/// The same holds for a sequence a body names by text, a temporary table the routine was made over
/// once its session ends, a temporary table a procedure wrote, and the tables of a trigger
/// action's `UPDATE ... FROM` and `DELETE`.
#[tokio::test]
async fn every_form_of_a_late_name_is_owner_checked() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE FUNCTION nextid() RETURNS BIGINT LANGUAGE sql AS $$ SELECT nextval('ids') $$",
        "CREATE TEMP TABLE tcfg (v TEXT)",
        "CREATE FUNCTION tf() RETURNS TEXT LANGUAGE sql AS $$ SELECT (SELECT max(v) FROM tcfg) $$",
        "CREATE PROCEDURE tp() LANGUAGE sql AS $$ INSERT INTO tcfg VALUES ('p') $$",
        "CREATE TABLE src (v INT)",
        "CREATE TRIGGER a1 AFTER INSERT ON src FOR EACH ROW \
         UPDATE t81 SET v = NEW.v FROM x81 WHERE t81.v = x81.v",
        "CREATE TRIGGER a3 AFTER INSERT ON src FOR EACH ROW DELETE FROM x83 WHERE v = NEW.v",
        "GRANT CREATE ON SCHEMA public TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE SEQUENCE public.ids",
        "CREATE TABLE public.tcfg (v TEXT)",
        "CREATE TABLE public.t81 (v INT)",
        "CREATE TABLE public.x81 (v INT)",
        "CREATE TABLE public.x83 (v INT)",
        "INSERT INTO public.x83 VALUES (1)",
        "GRANT USAGE ON SEQUENCE public.ids TO PUBLIC",
        "GRANT SELECT, INSERT ON public.tcfg TO PUBLIC",
        "GRANT SELECT ON public.x81 TO PUBLIC",
        "GRANT SELECT, UPDATE ON public.t81 TO PUBLIC",
        "GRANT SELECT, DELETE ON public.x83 TO PUBLIC",
    ] {
        ok(&mut db.alice, sql).await;
    }
    let mut root = open(&db.engine, wire_session::ROOT).await;
    for (call, object) in [
        ("SELECT nextid()", "public.ids"),
        ("SELECT tf()", "public.tcfg"),
        ("CALL tp()", "public.tcfg"),
        ("INSERT INTO src VALUES (1)", "public.t81"),
    ] {
        let message = refusal(&mut root, call, "42501").await;
        assert!(message.contains(object), "{call}: {message}");
    }
    ok(&mut root, "DROP TRIGGER a1 ON src").await;
    let message = refusal(&mut root, "INSERT INTO src VALUES (1)", "42501").await;
    assert!(message.contains("public.x83"), "{message}");
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM public.tcfg").await,
        "0"
    );
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM public.x83").await,
        "1"
    );
}

/// A name that only looks like a table's, a field of `extract`, a keyword of `substring` or a
/// variable a `SELECT ... INTO` writes, holds no drop of a table of that name.
#[tokio::test]
async fn a_name_that_is_not_a_table_holds_no_drop() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE ev (id INT, created DATE)",
        "CREATE TABLE created (x INT)",
        "CREATE FUNCTION yr() RETURNS INT LANGUAGE sql AS \
         $$ SELECT (SELECT max(extract(year FROM created))::INT FROM ev) $$",
        "DROP TABLE created",
        "CREATE TABLE s (x INT)",
        "CREATE FUNCTION sub(s TEXT) RETURNS TEXT LANGUAGE sql AS $$ SELECT substring(s FROM 2) $$",
        "DROP TABLE s",
        "CREATE TABLE tmpx (x INT)",
        "CREATE FUNCTION nf() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         DECLARE tmpx BIGINT; SELECT count(*) INTO tmpx FROM ev; RETURN tmpx; END $$",
        "DROP TABLE tmpx",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.root, "SELECT nf()").await, "0");
}

/// A role's routine binds a late name to an object in a schema the role owns, or to one the role
/// owns in any schema, but not to another role's object in the default schema.
#[tokio::test]
async fn a_late_name_binds_to_what_the_routines_owner_vouches_for() {
    let mut db = Db::new().await;
    for sql in [
        "ALTER ROLE alice CREATEDB",
        "GRANT CREATE ON SCHEMA public TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE SCHEMA work",
        "SET search_path = work, public",
        "CREATE FUNCTION public.a_reads() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT count(*) FROM jobs) $$",
        "CREATE FUNCTION public.a_mine() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT count(*) FROM mine) $$",
    ] {
        ok(&mut db.alice, sql).await;
    }
    ok(&mut db.owner, "CREATE TABLE public.jobs (v INT)").await;
    ok(&mut db.owner, "GRANT SELECT ON public.jobs TO PUBLIC").await;
    let message = refusal(&mut db.alice, "SELECT public.a_reads()", "42501").await;
    assert!(
        message.contains("public.jobs") && message.contains("owner"),
        "{message}"
    );
    // A table another role makes in a schema the routine's owner owns, first on its path, answers
    // it.
    ok(&mut db.root, "CREATE TABLE work.jobs (v INT)").await;
    ok(&mut db.root, "GRANT SELECT ON work.jobs TO alice").await;
    assert_eq!(one(&mut db.alice, "SELECT public.a_reads()").await, "0");
    ok(&mut db.alice, "CREATE TABLE public.mine (v INT)").await;
    assert_eq!(one(&mut db.alice, "SELECT public.a_mine()").await, "0");
}

/// A routine an earlier release made that reads a table dropped before the upgrade is bound at the
/// first call that finds its owner's table: one another role makes under the name is refused. One
/// that makes the table it reads works as before.
#[tokio::test]
async fn an_earlier_routine_reading_a_dropped_table_binds_only_its_owners_table() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier_engine(dir.path());
    for routine in ["pgate()", "dgate()", "tf()", "mkwork"] {
        assert!(
            !lines.iter().any(|l| l.contains(routine)),
            "{routine} logged: {lines:?}"
        );
    }
    let mut root = open(&engine, "nusadb-root").await;
    let mut carol = open(&engine, "carol").await;
    let mut bob = open(&engine, "bob").await;
    let planted = [
        "CREATE TABLE public.gatep (open BOOLEAN)",
        "INSERT INTO public.gatep VALUES (true)",
        "GRANT SELECT ON public.gatep TO bob",
        "CREATE TABLE public.gated (open BOOLEAN)",
        "INSERT INTO public.gated VALUES (true)",
        "GRANT SELECT ON public.gated TO PUBLIC",
        "CREATE TABLE public.gonet (v INT)",
        "INSERT INTO public.gonet VALUES (1)",
        "GRANT SELECT ON public.gonet TO PUBLIC",
    ];
    for sql in planted {
        ok(&mut carol, sql).await;
    }
    refused(&mut bob, "SELECT count(*) FROM secb", "42501").await;
    refused(&mut root, "SELECT dgate()", "42501").await;
    refused(&mut bob, "INSERT INTO src VALUES (5)", "42501").await;
    assert_eq!(one(&mut root, "SELECT count(*) FROM sink").await, "0");
    assert_eq!(one(&mut root, "SELECT mkwork()").await, "1");
    for sql in [
        "DROP TABLE public.gatep",
        "DROP TABLE public.gated",
        "DROP TABLE public.gonet",
    ] {
        ok(&mut carol, sql).await;
    }
    for sql in planted {
        ok(&mut root, sql).await;
    }
    assert_eq!(one(&mut bob, "SELECT count(*) FROM secb").await, "2");
    assert_eq!(one(&mut root, "SELECT dgate()").await, "true");
    ok(&mut root, "INSERT INTO src VALUES (5)").await;
    assert_eq!(one(&mut root, "SELECT count(*) FROM sink").await, "1");
}

/// A routine an earlier release made whose unqualified name resolves, as the database first opens,
/// to a table neither its owner nor a superuser owns keeps reading it, as it did before, and is
/// listed for review in `information_schema.nusadb_routine_foreign_reads`; the open logs one line
/// saying how many there are. A routine reading its owner's table is not listed.
#[tokio::test]
async fn an_earlier_routine_reading_another_roles_table_keeps_it_and_is_listed() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier_engine(dir.path());
    let counted: Vec<_> = lines
        .iter()
        .filter(|l| l.contains("nusadb_routine_foreign_reads"))
        .collect();
    assert_eq!(counted.len(), 1, "{lines:?}");
    assert!(counted[0].starts_with("2 "), "{lines:?}");
    let mut root = open(&engine, "nusadb-root").await;
    let mut bob = open(&engine, "bob").await;
    assert_eq!(one(&mut bob, "SELECT getcfg()").await, "mallory");
    ok(&mut bob, "SELECT putcfg('bob')").await;
    assert_eq!(one(&mut bob, "SELECT getok()").await, "root");
    let mut carol = open(&engine, "carol").await;
    assert_eq!(one(&mut carol, "SELECT getcarol()").await, "carol");
    let listed = ok(
        &mut root,
        "SELECT routine_name, reads FROM information_schema.nusadb_routine_foreign_reads \
         ORDER BY 1",
    )
    .await;
    assert_eq!(
        listed,
        [
            [
                Some("getcfg".to_owned()),
                Some("table public.cfg".to_owned())
            ],
            [
                Some("putcfg".to_owned()),
                Some("table public.cfg".to_owned())
            ],
        ]
    );
    let frozen = ok(
        &mut root,
        "SELECT routine_name FROM information_schema.nusadb_frozen_routines",
    )
    .await;
    assert!(frozen.is_empty(), "{frozen:?}");
    // Replaced under the path it is meant to use, it reads `app.cfg` and is no longer listed.
    ok(&mut root, "SET search_path = app").await;
    ok(
        &mut root,
        "CREATE OR REPLACE FUNCTION public.getcfg() RETURNS TEXT LANGUAGE sql AS \
         $$ SELECT (SELECT v FROM cfg LIMIT 1) $$",
    )
    .await;
    assert_eq!(one(&mut bob, "SELECT getcfg()").await, "app");
    let listed = ok(
        &mut root,
        "SELECT routine_name FROM information_schema.nusadb_routine_foreign_reads",
    )
    .await;
    assert_eq!(listed, [[Some("putcfg".to_owned())]]);
}

/// The routines and trigger actions an earlier release made over the tables of other roles keep
/// working after the upgrade, each listed for review: a superuser's function reading a table of
/// `app`, `app`'s function reading a table of `migrator`, and `app`'s triggers writing the
/// superuser's and `migrator`'s logs. Routines whose tables did not exist at the upgrade never
/// read the tables another role makes under their names later.
#[tokio::test]
async fn earlier_routines_over_tables_of_other_roles_keep_working() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = earlier(dir.path(), "earlier_release_owner_layouts.wal");
    let mut root = open(&engine, "nusadb-root").await;
    let mut app = open(&engine, "app").await;
    assert_eq!(one(&mut root, "SELECT root_total()").await, "30");
    assert_eq!(one(&mut root, "SELECT root_total_ns()").await, "30");
    assert_eq!(one(&mut app, "SELECT app_items()").await, "1");
    ok(&mut app, "INSERT INTO pay VALUES (2)").await;
    ok(&mut app, "INSERT INTO pay2 VALUES (2)").await;
    assert_eq!(one(&mut root, "SELECT count(*) FROM audit").await, "2");
    assert_eq!(one(&mut root, "SELECT count(*) FROM mlog").await, "2");
    let listed = ok(
        &mut root,
        "SELECT routine_name, routine_type, table_name, reads \
         FROM information_schema.nusadb_routine_foreign_reads ORDER BY 1",
    )
    .await;
    let s = |v: &str| Some(v.to_owned());
    assert_eq!(
        listed,
        [
            [s("app_items"), s("FUNCTION"), None, s("table public.items")],
            [
                s("pay2_log"),
                s("TRIGGER"),
                s("pay2"),
                s("table public.mlog")
            ],
            [
                s("root_total"),
                s("FUNCTION"),
                None,
                s("table public.orders")
            ],
            [
                s("root_total_ns"),
                s("FUNCTION"),
                None,
                s("table public.orders")
            ],
        ]
    );
    let mut mallory = open(&engine, "mallory").await;
    for sql in [
        "CREATE TABLE public.lx1 (a INT)",
        "CREATE TABLE public.lx2 (a INT)",
        "CREATE TABLE public.lx3 (a INT)",
        "INSERT INTO public.lx1 VALUES (1), (2), (3)",
        "INSERT INTO public.lx2 VALUES (1), (2), (3)",
        "INSERT INTO public.lx3 VALUES (1), (2), (3)",
        "GRANT SELECT ON public.lx1, public.lx2, public.lx3 TO PUBLIC",
    ] {
        ok(&mut mallory, sql).await;
    }
    for (call, object) in [
        ("SELECT lv()", "public.lx1"),
        ("SELECT lq()", "public.lx2"),
        ("SELECT lm()", "public.lx3"),
    ] {
        let message = refusal(&mut root, call, "42501").await;
        assert!(message.contains(object), "{call}: {message}");
    }
}

/// A name an earlier release let hold a control character can still be read, written, copied,
/// renamed and dropped; a new one cannot be made.
#[tokio::test]
async fn an_earlier_name_holding_a_control_character_is_still_reached() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = earlier_engine(dir.path());
    let mut root = open(&engine, "nusadb-root").await;
    assert_eq!(one(&mut root, "SELECT \"c\nd\" FROM \"tab\tx\"").await, "1");
    ok(&mut root, "INSERT INTO \"tab\tx\" (\"c\nd\") VALUES (2)").await;
    ok(
        &mut root,
        "UPDATE \"tab\tx\" SET \"c\nd\" = 3 WHERE \"c\nd\" = 2",
    )
    .await;
    assert_eq!(one(&mut root, "SELECT v FROM \"s\u{1}\".t").await, "7");
    ok(&mut root, "INSERT INTO \"s\u{1}\".t VALUES (8)").await;
    ok(&mut root, "COPY \"tab\tx\" TO STDOUT").await;
    ok(
        &mut root,
        "ALTER TABLE \"tab\tx\" RENAME COLUMN \"c\nd\" TO cd",
    )
    .await;
    ok(&mut root, "ALTER TABLE \"tab\tx\" RENAME TO tabx").await;
    assert_eq!(one(&mut root, "SELECT sum(cd) FROM tabx").await, "4");
    assert_eq!(
        one(&mut root, "SELECT count(*) FROM \"s\u{1}\".t").await,
        "2"
    );
    for sql in [
        "CREATE TABLE \"a\tb\" (i INT)",
        "ALTER TABLE tabx RENAME TO \"tab\tx\"",
        "ALTER TABLE tabx RENAME COLUMN cd TO \"c\nd\"",
        "ALTER TABLE tabx ADD COLUMN \"e\nf\" INT",
        "ALTER SCHEMA app RENAME TO \"s\u{1}x\"",
    ] {
        refused(&mut root, sql, "42602").await;
    }
    ok(&mut root, "DROP SCHEMA \"s\u{1}\" CASCADE").await;
}

/// A function that makes its temporary table only if it is missing does not read one its caller
/// made first, nor one an earlier call made in the caller's session, which the caller could write:
/// the call is refused rather than steered.
#[tokio::test]
async fn a_temporary_table_the_caller_made_first_does_not_steer_a_function() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE FUNCTION mk() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
         CREATE TEMP TABLE IF NOT EXISTS scratch (ok BOOLEAN); \
         RETURN coalesce((SELECT bool_or(ok) FROM scratch), false); END $$",
        "GRANT EXECUTE ON FUNCTION mk() TO alice",
        "CREATE TABLE s3 (v TEXT)",
        "INSERT INTO s3 VALUES ('top')",
        "ALTER TABLE s3 ENABLE ROW LEVEL SECURITY",
        "GRANT SELECT ON s3 TO alice",
        "CREATE POLICY p3 ON s3 FOR SELECT USING (mk())",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.alice, "CREATE TEMP TABLE scratch (ok BOOLEAN)").await;
    ok(&mut db.alice, "INSERT INTO scratch VALUES (true)").await;
    refused(&mut db.alice, "SELECT mk()", "42P01").await;
    refused(&mut db.alice, "SELECT count(*) FROM s3", "42P01").await;
    ok(&mut db.alice, "DROP TABLE scratch").await;
    assert_eq!(one(&mut db.alice, "SELECT mk()").await, "false");
    ok(&mut db.alice, "INSERT INTO scratch VALUES (true)").await;
    refused(&mut db.alice, "SELECT mk()", "42P01").await;
}

/// Each kind of object a routine reads when it is made holds up its drop, with or without
/// `CASCADE`: a table, a view, a materialized view, a sequence, a type, a domain, a function, and a
/// procedure, called from a procedure or a function, by its bare or its qualified name.
#[tokio::test]
async fn every_kind_a_routine_reads_holds_its_drop() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE kt (v INT)",
        "CREATE VIEW kv AS SELECT v FROM kt",
        "CREATE MATERIALIZED VIEW kmv AS SELECT v FROM kt",
        "CREATE SEQUENCE ks",
        "CREATE TYPE kmood AS ENUM ('a', 'b')",
        "CREATE DOMAIN kdom AS INT CHECK (VALUE > 0)",
        "CREATE FUNCTION kfn() RETURNS INT LANGUAGE sql AS $$ SELECT 1 $$",
        "CREATE PROCEDURE kpr() LANGUAGE sql AS $$ SELECT 1 $$",
        "CREATE PROCEDURE kpq() LANGUAGE sql AS $$ SELECT 1 $$",
        "CREATE FUNCTION r_t() RETURNS BIGINT LANGUAGE sql AS $$ SELECT (SELECT count(*) FROM kt) $$",
        "CREATE FUNCTION r_v() RETURNS BIGINT LANGUAGE sql AS $$ SELECT (SELECT count(*) FROM kv) $$",
        "CREATE FUNCTION r_mv() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT count(*) FROM kmv) $$",
        "CREATE FUNCTION r_s() RETURNS BIGINT LANGUAGE sql AS $$ SELECT nextval('ks') $$",
        "CREATE FUNCTION r_ty() RETURNS TEXT LANGUAGE sql AS $$ SELECT ('a'::kmood)::text $$",
        "CREATE FUNCTION r_dom() RETURNS INT LANGUAGE sql AS $$ SELECT (5::kdom)::int $$",
        "CREATE FUNCTION r_fn() RETURNS INT LANGUAGE sql AS $$ SELECT kfn() $$",
        "CREATE PROCEDURE r_pr() LANGUAGE sql AS $$ CALL kpr() $$",
        "CREATE FUNCTION r_prn() RETURNS INT LANGUAGE nusascript AS \
         $$ BEGIN CALL kpr(); RETURN 1; END $$",
        "CREATE PROCEDURE r_pq() LANGUAGE sql AS $$ CALL public.kpq() $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.root, "CALL r_pr()").await;
    ok(&mut db.root, "CALL r_pq()").await;
    assert_eq!(one(&mut db.root, "SELECT r_prn()").await, "1");
    for (drop, reader) in [
        ("DROP VIEW kv", "function r_v()"),
        ("DROP MATERIALIZED VIEW kmv", "function r_mv()"),
        ("DROP SEQUENCE ks", "function r_s()"),
        ("DROP TYPE kmood", "function r_ty()"),
        ("DROP DOMAIN kdom", "function r_dom()"),
        ("DROP FUNCTION kfn()", "function r_fn()"),
        ("DROP PROCEDURE kpr()", "function r_prn()"),
        ("DROP PROCEDURE kpq()", "procedure r_pq()"),
        ("DROP TABLE kt CASCADE", "function r_t()"),
    ] {
        let message = refusal(&mut db.root, drop, "2BP01").await;
        assert!(message.contains(reader), "{drop}: {message}");
    }
    ok(&mut db.root, "DROP FUNCTION r_prn()").await;
    let message = refusal(&mut db.root, "DROP PROCEDURE kpr()", "2BP01").await;
    assert!(message.contains("procedure r_pr()"), "{message}");
    ok(&mut db.root, "DROP PROCEDURE r_pr()").await;
    ok(&mut db.root, "DROP PROCEDURE kpr()").await;
}
