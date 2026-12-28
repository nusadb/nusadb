//! Every table a routine body or a trigger action names is bound when it is made, whatever comes
//! before it in the statement: a parameter, a declared variable, a loop variable, a
//! `SELECT ... INTO` target, a name it assigns to, a field of `NEW` or `OLD`, a trigger variable,
//! or a statement of an exception handler. A name that resolves to nothing then is looked up at
//! each call, which reads the object it finds only when the routine's owner may vouch for it (its
//! owner or a superuser owns it, whoever owns its schema), and is refused with `42501` when another
//! role's object answers it. A call writes nothing
//! about what it found, so it never conflicts with its caller's transaction, and every kind of
//! object a routine was bound to when it was made holds up its drop.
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
//!
//! The fixture `earlier_release_conditions.wal` is the log of another data directory that release
//! wrote, with the roles `alice` and `carol` (`CREATEDB`) and `bob`, and:
//!
//! - `carol`'s schema `shared` with the sequence `ids` (from 100) and the function `okf(x)`
//!   (`x > 0`), both usable by every role;
//! - `alice`'s schema `app` with the sequences `aseq` (from 300) and `ids` (from 500), her
//!   `public.pseq` (from 400), the table `log (m)` and the trigger function `note()` writing
//!   `TG_NAME:NEW.id` into it;
//! - `app.t (id)`, writable by every role, with the triggers `wf` (`WHEN (shared.okf(new.id))`),
//!   `ws` (`WHEN (nextval('shared.ids') > 0)`), and `la` and `lp`, made under the path `app, public`
//!   with `WHEN (nextval('aseq') > 0)` and `WHEN (nextval('pseq') > 0)`, all running `note()`;
//!   `bob`'s insert of `1` failed there, as `aseq` was not on his path;
//! - `app.z (id)` with the trigger `lz`, `WHEN (nextval('zseq') > 0)`, naming a sequence that does
//!   not exist;
//! - `app.f()` (SQL) returning `nextval('ids')`, made under the path `app, public`.
//!
//! The fixture `earlier_release_foreign_sequences.wal` is the log of another data directory that
//! release wrote, with the roles `alice` (`CREATEDB`), `bob` and `mallory`, and:
//!
//! - `alice`'s schema `app`, in which `mallory` made the sequences `mapp` (from 7000) and `ids`
//!   (from 7100) while she could, and `alice` made `own` (from 9000), all usable by every role;
//! - `app.log (m)`, the trigger function `note()` writing `TG_NAME:NEW.id` into it, and `app.t
//!   (id)` with the triggers `ta` (`WHEN (nextval('mapp') < 7050)`) and `tb` (`WHEN
//!   (nextval('own') > 0)`), both running `note()`;
//! - `alice`'s `app.f()` (SQL) and `app.h()` (NusaScript) returning `nextval('ids')` and `app.o()`
//!   (SQL) returning `nextval('own')`, all callable by every role;
//! - `alice`'s insert of `1` under the path `app, public`, which both triggers logged, and her call
//!   of the three functions, which took `7100`, `7101` and `9001`.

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
/// which names are not bound yet. Each call checks the table it finds: one another role makes under
/// the name once the table drops is refused.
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
    // It names who may own what a call reads, not who may create in its schema.
    assert!(
        raised.iter().all(|n| !n.contains("may create in")
            && (!n.contains("table latert") || n.contains("its owner, a superuser or"))),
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
    ok(&mut db.root, "DROP TABLE latert").await;
    ok(&mut db.alice, "CREATE TABLE public.latert (v INT)").await;
    ok(&mut db.alice, "GRANT SELECT ON public.latert TO PUBLIC").await;
    let message = refusal(&mut db.root, "SELECT later()", "42501").await;
    assert!(message.contains("public.latert"), "{message}");
    ok(&mut db.alice, "DROP TABLE public.latert").await;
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
    // Once the superuser's own objects answer the names, the calls read them.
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
    // No call keeps what it read: the table drops, and alice's under the name is refused again.
    ok(&mut db.root, "DROP TABLE public.x60").await;
    ok(&mut db.alice, "CREATE TABLE public.x60 (a INT)").await;
    refused(&mut db.root, "SELECT v60()", "42501").await;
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

/// A routine an earlier release made that reads a table dropped before the upgrade reads its
/// owner's table once one is made: one another role makes under the name is refused. One that
/// makes the table it reads works as before.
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

/// A call that reads a table its routine was made before, in a `SERIALIZABLE` transaction, writes
/// nothing: the transaction commits, so does another session's that called the routine
/// meanwhile, and so does an insert firing a trigger function made before the table it writes.
#[tokio::test]
async fn a_late_name_read_in_a_serializable_transaction_commits() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE acc (id INT PRIMARY KEY, bal INT)",
        "INSERT INTO acc VALUES (1, 100)",
        "CREATE FUNCTION lf() RETURNS BIGINT LANGUAGE sql AS $$ SELECT (SELECT count(*) FROM lt) $$",
        "CREATE TABLE lt (x INT)",
        "CREATE FUNCTION lg() RETURNS BIGINT LANGUAGE sql AS $$ SELECT (SELECT count(*) FROM lgt) $$",
        "CREATE TABLE lgt (x INT)",
        "GRANT EXECUTE ON FUNCTION lg() TO alice",
        "GRANT SELECT ON lgt TO alice",
        "CREATE TABLE alicet (x INT)",
        "GRANT INSERT ON alicet TO alice",
        "CREATE FUNCTION trgf() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO taudit VALUES (NEW.id); RETURN NEW; END $$",
        "CREATE TABLE tord (id INT)",
        "CREATE TABLE taudit (id INT)",
        "CREATE TRIGGER tt AFTER INSERT ON tord FOR EACH ROW EXECUTE FUNCTION trgf()",
    ] {
        ok(&mut db.root, sql).await;
    }
    for _ in 0..2 {
        ok(&mut db.root, "BEGIN ISOLATION LEVEL SERIALIZABLE").await;
        assert_eq!(one(&mut db.root, "SELECT lf()").await, "0");
        ok(&mut db.root, "UPDATE acc SET bal = bal - 1 WHERE id = 1").await;
        ok(&mut db.root, "COMMIT").await;
    }
    ok(&mut db.root, "BEGIN ISOLATION LEVEL SERIALIZABLE").await;
    ok(&mut db.root, "INSERT INTO tord VALUES (1)").await;
    ok(&mut db.root, "COMMIT").await;
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM taudit").await, "1");
    ok(&mut db.alice, "BEGIN ISOLATION LEVEL SERIALIZABLE").await;
    assert_eq!(one(&mut db.alice, "SELECT 1").await, "1");
    assert_eq!(one(&mut db.root, "SELECT lg()").await, "0");
    assert_eq!(one(&mut db.alice, "SELECT lg()").await, "0");
    ok(&mut db.alice, "INSERT INTO alicet VALUES (1)").await;
    ok(&mut db.alice, "COMMIT").await;
    ok(
        &mut db.root,
        "SET default_transaction_isolation = 'serializable'",
    )
    .await;
    ok(&mut db.root, "UPDATE acc SET bal = lf() + 7").await;
    assert_eq!(one(&mut db.root, "SELECT bal FROM acc").await, "7");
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

/// A function a row-level security policy or a view calls reads only the temporary tables its own
/// call made, never one its caller made first, so the caller cannot steer what the policy or the
/// view returns; a statement that reaches the policy from a body the caller called directly is
/// protected the same way. A `DROP TABLE` such a function runs never drops the caller's table.
#[tokio::test]
async fn a_temporary_table_the_caller_made_does_not_steer_a_policy_or_a_view() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE FUNCTION mk() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
         CREATE TEMP TABLE IF NOT EXISTS scratch (ok BOOLEAN); \
         RETURN coalesce((SELECT bool_or(ok) FROM scratch), false); END $$",
        "CREATE FUNCTION dr() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
         DROP TABLE IF EXISTS scratch; RETURN true; END $$",
        "CREATE TABLE s3 (v TEXT)",
        "INSERT INTO s3 VALUES ('top')",
        "ALTER TABLE s3 ENABLE ROW LEVEL SECURITY",
        "GRANT SELECT ON s3 TO alice",
        "CREATE POLICY p3 ON s3 FOR SELECT USING (mk())",
        "CREATE TABLE s4 (v TEXT)",
        "INSERT INTO s4 VALUES ('top')",
        "ALTER TABLE s4 ENABLE ROW LEVEL SECURITY",
        "GRANT SELECT ON s4 TO alice",
        "CREATE POLICY p4 ON s4 FOR SELECT USING (dr())",
        "CREATE FUNCTION rd() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         RETURN (SELECT count(*) FROM s3); END $$",
        "CREATE VIEW vmk AS SELECT mk() AS m",
        "GRANT SELECT ON vmk TO alice",
        "CREATE VIEW vdr AS SELECT dr() AS m",
        "GRANT SELECT ON vdr TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.alice, "CREATE TEMP TABLE scratch (ok BOOLEAN)").await;
    ok(&mut db.alice, "INSERT INTO scratch VALUES (true)").await;
    // Called directly, the function reads the session's table, as the session itself would.
    assert_eq!(one(&mut db.alice, "SELECT mk()").await, "true");
    refused(&mut db.alice, "SELECT count(*) FROM s3", "42P01").await;
    refused(&mut db.alice, "SELECT m FROM vmk", "42P01").await;
    refused(&mut db.alice, "SELECT rd()", "42P01").await;
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM s4").await, "1");
    assert_eq!(one(&mut db.alice, "SELECT m FROM vdr").await, "true");
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM scratch").await,
        "1"
    );
    // Without one, the policy's call makes its own table and reads it.
    ok(&mut db.alice, "DROP TABLE scratch").await;
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM s3").await, "0");
    ok(&mut db.alice, "INSERT INTO scratch VALUES (true)").await;
    refused(&mut db.alice, "SELECT count(*) FROM s3", "42P01").await;
    // A session running as the function's owner, or as a superuser, steers no one but itself.
    assert_eq!(one(&mut db.root, "SELECT m FROM vmk").await, "false");
    ok(&mut db.root, "INSERT INTO scratch VALUES (true)").await;
    assert_eq!(one(&mut db.root, "SELECT m FROM vmk").await, "true");
}

/// A write through an auto-updatable view analyzes the view's filter and check option as a read of
/// the view does: a function they call does not read the writer's temporary table, so the writer
/// cannot widen the rows an `UPDATE` or a `DELETE` reaches, nor pass a row the check refuses.
#[tokio::test]
async fn a_temporary_table_the_writer_made_does_not_steer_a_view_it_writes_through() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE vt (id INT, who TEXT, v INT)",
        "INSERT INTO vt VALUES (1, 'root', 10), (2, 'alice', 20)",
        "CREATE FUNCTION shown(o TEXT) RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
         IF o = 'alice' THEN RETURN true; END IF; \
         RETURN (SELECT count(*) FROM scr) > 0; END $$",
        "CREATE VIEW vv AS SELECT * FROM vt WHERE shown(who)",
        "CREATE VIEW vvc AS SELECT * FROM vt WHERE shown(who) WITH CHECK OPTION",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON vv TO alice",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON vvc TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.alice, "CREATE TEMP TABLE scr (v INT)").await;
    ok(&mut db.alice, "INSERT INTO scr VALUES (1)").await;
    // Called directly, the function reads the session's table, as the session itself would.
    assert_eq!(one(&mut db.alice, "SELECT shown('root')").await, "true");
    refused(&mut db.alice, "SELECT count(*) FROM vv", "42P01").await;
    refused(&mut db.alice, "UPDATE vv SET v = 99 WHERE id = 1", "42P01").await;
    refused(&mut db.alice, "DELETE FROM vv WHERE id = 1", "42P01").await;
    refused(
        &mut db.alice,
        "INSERT INTO vvc VALUES (3, 'root', 30)",
        "42P01",
    )
    .await;
    refused(
        &mut db.alice,
        "UPDATE vvc SET who = 'root' WHERE id = 2",
        "42P01",
    )
    .await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(id || ':' || who || ':' || v, ',' ORDER BY id) FROM vt"
        )
        .await,
        "1:root:10,2:alice:20"
    );
}

/// A function the session calls itself works with the session's temporary tables as a statement
/// of the session would, for a caller that does not own it: one that drops and makes its scratch
/// table on each call, one that makes it only if it is missing, two that share a scratch name, and a
/// helper that reads the table the function calling it made.
#[tokio::test]
async fn a_function_the_session_calls_works_with_its_temporary_tables() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE FUNCTION scr_ine(n INT) RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         CREATE TEMP TABLE IF NOT EXISTS scr (a INT); INSERT INTO scr VALUES (n); \
         RETURN (SELECT count(*) FROM scr); END $$",
        "CREATE FUNCTION scr_drop(n INT) RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         DROP TABLE IF EXISTS scr2; CREATE TEMP TABLE scr2 (a INT); \
         INSERT INTO scr2 VALUES (n); RETURN (SELECT count(*) FROM scr2); END $$",
        "CREATE FUNCTION pd1() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         CREATE TEMP TABLE wd (a INT); INSERT INTO wd VALUES (1); \
         RETURN (SELECT count(*) FROM wd); END $$",
        "CREATE FUNCTION pd2() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         DROP TABLE IF EXISTS wd; RETURN 0; END $$",
        "CREATE FUNCTION helper_cnt() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         RETURN (SELECT count(*) FROM work5); END $$",
        "CREATE FUNCTION outer5() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         CREATE TEMP TABLE work5 (a INT); INSERT INTO work5 VALUES (1), (2); \
         RETURN helper_cnt(); END $$",
    ] {
        ok(&mut db.owner, sql).await;
    }
    for function in [
        "scr_ine(INT)",
        "scr_drop(INT)",
        "pd1()",
        "pd2()",
        "helper_cnt()",
        "outer5()",
    ] {
        ok(
            &mut db.owner,
            &format!("GRANT EXECUTE ON FUNCTION {function} TO alice"),
        )
        .await;
    }
    for (sql, want) in [
        ("SELECT scr_ine(1)", "1"),
        ("SELECT scr_ine(2)", "2"),
        ("SELECT scr_drop(1)", "1"),
        ("SELECT scr_drop(2)", "1"),
        ("SELECT pd1()", "1"),
        ("SELECT pd2()", "0"),
        ("SELECT pd1()", "1"),
        ("SELECT outer5()", "2"),
    ] {
        assert_eq!(one(&mut db.alice, sql).await, want, "{sql}");
    }
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM scr").await, "2");
    ok(&mut db.alice, "BEGIN").await;
    assert_eq!(one(&mut db.alice, "SELECT scr_ine(3)").await, "3");
    ok(&mut db.alice, "ROLLBACK").await;
}

/// Owning a schema vouches for nothing in it: a late name of a routine reads another role's object
/// in a schema the routine's owner owns no more than in the default schema, whoever may create
/// there, and reads it once the routine's owner owns the object.
#[tokio::test]
async fn the_owner_of_a_schema_vouches_for_nothing_in_it() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA ops",
        "CREATE FUNCTION public.rg() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT coalesce((SELECT bool_or(ok) FROM ops.rflags), false) $$",
        "GRANT USAGE, CREATE ON SCHEMA ops TO alice",
        "CREATE SCHEMA osch",
        "ALTER SCHEMA osch OWNER TO owner",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.alice, "CREATE TABLE ops.rflags (ok BOOLEAN)").await;
    ok(&mut db.alice, "INSERT INTO ops.rflags VALUES (true)").await;
    ok(&mut db.alice, "GRANT SELECT ON ops.rflags TO PUBLIC").await;
    let message = refusal(&mut db.root, "SELECT public.rg()", "42501").await;
    assert!(
        message.contains("ops.rflags") && message.contains("alice"),
        "{message}"
    );
    // The owner's own schema, in which only the owner may create: a table another role owns
    // there (given to it, or left by it from a time it could create there) is refused all the same.
    for sql in [
        "CREATE FUNCTION osch.of() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT count(*) FROM osch.cfg) $$",
        "CREATE TABLE osch.cfg (v INT)",
        "INSERT INTO osch.cfg VALUES (1)",
    ] {
        ok(&mut db.owner, sql).await;
    }
    ok(&mut db.root, "ALTER TABLE osch.cfg OWNER TO alice").await;
    ok(&mut db.alice, "GRANT SELECT ON osch.cfg TO PUBLIC").await;
    let message = refusal(&mut db.owner, "SELECT osch.of()", "42501").await;
    assert!(
        message.contains("osch.cfg") && message.contains("alice"),
        "{message}"
    );
    ok(&mut db.root, "ALTER TABLE osch.cfg OWNER TO owner").await;
    assert_eq!(one(&mut db.owner, "SELECT osch.of()").await, "1");
}

/// A sequence a `nextval`, `currval` or `setval` call names with its schema, in either spelling,
/// is reached when the routine is made and holds up its drop, by itself or with its schema.
#[tokio::test]
async fn a_sequence_named_with_its_schema_holds_its_drop() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "ALTER SCHEMA app OWNER TO owner").await;
    for body in [
        "LANGUAGE sql AS $$ SELECT nextval('app.ids') $$",
        "LANGUAGE nusascript AS $$ BEGIN RETURN nextval('\"app\".\"ids\"'); END $$",
        "LANGUAGE nusascript AS $$ BEGIN PERFORM nextval('app.ids'); \
         RETURN currval('app.ids'); END $$",
        "LANGUAGE sql AS $$ SELECT setval('app.\"ids\"', 100) $$",
    ] {
        ok(&mut db.owner, "CREATE SEQUENCE app.ids").await;
        ok(
            &mut db.owner,
            &format!("CREATE FUNCTION rs() RETURNS BIGINT {body}"),
        )
        .await;
        one(&mut db.owner, "SELECT rs()").await;
        for drop in ["DROP SEQUENCE app.ids", "DROP SCHEMA app CASCADE"] {
            let message = refusal(&mut db.owner, drop, "2BP01").await;
            assert!(message.contains("function rs()"), "{body}: {message}");
        }
        ok(&mut db.owner, "DROP FUNCTION rs()").await;
        ok(&mut db.owner, "DROP SEQUENCE app.ids").await;
    }
}

/// A sequence named with its schema that does not exist when the routine is made, or whose name
/// the body computes, is read at a call only when the routine's owner or a superuser owns it; a
/// schema another role made since under the name the body wrote is refused.
#[tokio::test]
async fn a_late_sequence_named_with_its_schema_is_checked_at_each_call() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA app",
        "ALTER SCHEMA app OWNER TO owner",
        "CREATE SCHEMA zz",
        "ALTER SCHEMA zz OWNER TO owner",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE FUNCTION n3() RETURNS BIGINT LANGUAGE sql AS $$ SELECT nextval('app.late') $$",
        "CREATE FUNCTION s3() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT setval('app.late', 5) $$",
        "CREATE FUNCTION c3() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT currval('\"app\".late') $$",
        "CREATE FUNCTION n6() RETURNS BIGINT LANGUAGE nusascript AS \
         $$ BEGIN RETURN nextval('app.' || 'late'); END $$",
        "CREATE FUNCTION n5() RETURNS BIGINT LANGUAGE sql AS $$ SELECT nextval('zz.s') $$",
        "CREATE FUNCTION n7() RETURNS BIGINT LANGUAGE nusascript AS \
         $$ BEGIN RETURN nextval('zz' || '.s'); END $$",
        "GRANT USAGE, CREATE ON SCHEMA app TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    ok(&mut db.alice, "CREATE SEQUENCE app.late START 666").await;
    ok(&mut db.alice, "GRANT USAGE ON SEQUENCE app.late TO PUBLIC").await;
    for call in ["SELECT n3()", "SELECT s3()", "SELECT c3()", "SELECT n6()"] {
        let message = refusal(&mut db.owner, call, "42501").await;
        assert!(
            message.contains("app.late") && message.contains("alice"),
            "{call}: {message}"
        );
    }
    ok(&mut db.root, "ALTER SEQUENCE app.late OWNER TO owner").await;
    assert_eq!(one(&mut db.owner, "SELECT n3()").await, "666");
    assert_eq!(one(&mut db.owner, "SELECT n6()").await, "667");
    // The schema is dropped and another role's made under its name.
    ok(&mut db.owner, "DROP SCHEMA zz").await;
    ok(&mut db.root, "CREATE SCHEMA zz").await;
    ok(&mut db.root, "ALTER SCHEMA zz OWNER TO alice").await;
    ok(&mut db.alice, "CREATE SEQUENCE zz.s START 777").await;
    ok(&mut db.alice, "GRANT USAGE ON SCHEMA zz TO PUBLIC").await;
    ok(&mut db.alice, "GRANT USAGE ON SEQUENCE zz.s TO PUBLIC").await;
    for call in ["SELECT n5()", "SELECT n7()"] {
        let message = refusal(&mut db.owner, call, "42P01").await;
        assert!(message.contains("schema zz"), "{call}: {message}");
    }
}

/// The default of a column a routine body writes (named with its schema or not, or a `SERIAL`
/// column's) is the table's text: it resolves as the writer's own statement would, and is not held
/// to the routine's owner. A sequence name the routine is handed is the routine's to resolve: one
/// without a schema is looked up in the routine's path, not the caller's, and the sequence found is
/// read when the routine's owner, a superuser or the role calling owns it; a third role's is
/// refused (`42501`), in a NusaScript body as in an inlined SQL function.
#[tokio::test]
async fn a_sequence_name_a_routine_is_handed_is_read_on_its_owners_or_callers_terms() {
    let mut db = Db::new().await;
    for sql in ["CREATE SCHEMA asch", "ALTER SCHEMA asch OWNER TO alice"] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE SEQUENCE aseq",
        "CREATE TABLE ad (id BIGINT DEFAULT nextval('aseq'), v INT)",
        "CREATE TABLE ats (id SERIAL, v INT)",
        "CREATE SEQUENCE asch.q",
        "CREATE TABLE aq (id BIGINT DEFAULT nextval('asch.q'), v INT)",
        "GRANT USAGE ON SCHEMA asch TO PUBLIC",
        "GRANT INSERT, SELECT ON ad, ats, aq TO PUBLIC",
        "GRANT USAGE, SELECT ON SEQUENCE aseq, asch.q, ats_id_seq TO PUBLIC",
    ] {
        ok(&mut db.alice, sql).await;
    }
    for sql in [
        "CREATE FUNCTION ins_d() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         INSERT INTO ad (v) VALUES (1); RETURN (SELECT max(id) FROM ad); END $$",
        "CREATE FUNCTION ins_t() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         INSERT INTO ats (v) VALUES (1); RETURN (SELECT max(id) FROM ats); END $$",
        "CREATE FUNCTION ins_q() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         INSERT INTO aq (v) VALUES (1); RETURN (SELECT max(id) FROM aq); END $$",
        "CREATE PROCEDURE pq() LANGUAGE sql AS $$ INSERT INTO aq (v) VALUES (2) $$",
        "CREATE FUNCTION next_for(s TEXT) RETURNS BIGINT LANGUAGE nusascript AS \
         $$ BEGIN RETURN nextval(s); END $$",
        "CREATE FUNCTION next_for_sql(s TEXT) RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT nextval(s) $$",
        "GRANT EXECUTE ON FUNCTION ins_d(), ins_t(), ins_q(), next_for(TEXT), \
         next_for_sql(TEXT) TO alice",
        "GRANT EXECUTE ON PROCEDURE pq() TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    assert_eq!(one(&mut db.owner, "SELECT ins_d()").await, "1");
    assert_eq!(one(&mut db.alice, "SELECT ins_d()").await, "2");
    assert_eq!(one(&mut db.owner, "SELECT ins_t()").await, "1");
    assert_eq!(one(&mut db.owner, "SELECT ins_q()").await, "1");
    ok(&mut db.alice, "CALL pq()").await;
    assert_eq!(one(&mut db.alice, "SELECT ins_q()").await, "3");
    assert_eq!(one(&mut db.alice, "SELECT next_for('asch.q')").await, "4");
    assert_eq!(
        one(&mut db.alice, "SELECT next_for_sql('asch.q')").await,
        "5"
    );
    // Without a schema, the name is looked up in the routine's path: the caller's is passed over.
    ok(&mut db.alice, "SET search_path = asch, public").await;
    refused(&mut db.alice, "SELECT next_for('q')", "42704").await;
    refused(&mut db.alice, "SELECT next_for_sql('q')", "42704").await;
    // A third role's sequence is refused to every caller but that role.
    ok(&mut db.root, "CREATE ROLE mallory LOGIN").await;
    for sql in ["CREATE SCHEMA msch", "ALTER SCHEMA msch OWNER TO mallory"] {
        ok(&mut db.root, sql).await;
    }
    let mut mallory = open(&db.engine, "mallory").await;
    for sql in [
        "CREATE SEQUENCE msch.q START 900",
        "GRANT USAGE ON SCHEMA msch TO PUBLIC",
        "GRANT ALL ON SEQUENCE msch.q TO PUBLIC",
    ] {
        ok(&mut mallory, sql).await;
    }
    for call in ["SELECT next_for('msch.q')", "SELECT next_for_sql('msch.q')"] {
        for conn in [&mut db.alice, &mut db.owner] {
            let message = refusal(conn, call, "42501").await;
            assert!(message.contains("which mallory owns"), "{call}: {message}");
        }
    }
    ok(
        &mut db.owner,
        "GRANT EXECUTE ON FUNCTION next_for(TEXT) TO mallory",
    )
    .await;
    assert_eq!(one(&mut mallory, "SELECT next_for('msch.q')").await, "900");
}

/// A sequence name the body of a SQL function builds (joined from literals, put through a built-in
/// function, cast to `regclass`, picked by a parameter, or built by `concat()`, which is not folded)
/// is the function's to resolve, whether the call is inlined or run once per row: it resolves
/// through the function's record and path, never the caller's. Once the schema is dropped and a
/// third role makes one under its name, a name the record holds is refused with `42P01`, and one
/// computed as the call runs with `42501`, for `nextval`, `setval` and `currval` alike. A view and
/// a policy that compute a sequence name are held to their owner the same way.
#[tokio::test]
async fn a_sequence_name_a_sql_function_builds_is_its_own() {
    let mut db = Db::new().await;
    for sql in ["CREATE SCHEMA app", "ALTER SCHEMA app OWNER TO owner"] {
        ok(&mut db.root, sql).await;
    }
    let calls = [
        "SELECT s_comp()",
        "SELECT s_low()",
        "SELECT s_regc()",
        "SELECT s_set()",
        "SELECT s_cur()",
        "SELECT p_comp((random() * 0)::INT)",
        "SELECT pick(1)",
    ];
    let computed = [
        "SELECT s_cat()",
        "SELECT n FROM vcat",
        "SELECT count(*) FROM pt",
    ];
    for sql in [
        "GRANT USAGE ON SCHEMA app TO PUBLIC",
        "CREATE FUNCTION s_comp() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT nextval('app.' || 'late') $$",
        "CREATE FUNCTION s_low() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT nextval(lower('APP.LATE')) $$",
        "CREATE FUNCTION s_regc() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT nextval(('app.' || 'late')::regclass) $$",
        "CREATE FUNCTION s_set() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT setval('app.' || 'late', 50) $$",
        "CREATE FUNCTION s_cur() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT currval('app' || '.late') $$",
        "CREATE FUNCTION p_comp(x INT) RETURNS BIGINT LANGUAGE sql STRICT AS \
         $$ SELECT nextval('app.' || 'late') + x - x $$",
        "CREATE FUNCTION pick(x INT) RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT nextval(CASE WHEN x > 0 THEN 'app.late' ELSE 'app.none' END) $$",
        "CREATE SEQUENCE ids START 100",
        "GRANT USAGE ON SEQUENCE ids TO PUBLIC",
        "CREATE FUNCTION nx() RETURNS BIGINT LANGUAGE sql AS $$ SELECT nextval('i' || 'ds') $$",
        "CREATE FUNCTION px(x INT) RETURNS BIGINT LANGUAGE sql STRICT AS \
         $$ SELECT nextval('i' || 'ds') + x - x $$",
        "CREATE FUNCTION s_cat() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT nextval(concat('app.', 'late')) $$",
        "CREATE VIEW vcat AS SELECT nextval(concat('app.', 'late')) AS n",
        "CREATE TABLE pt (id INT)",
        "INSERT INTO pt VALUES (1)",
        "ALTER TABLE pt ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY pp ON pt FOR SELECT USING (nextval(concat('app.', 'late')) > 0)",
        "GRANT SELECT ON vcat, pt TO PUBLIC",
        "CREATE SEQUENCE app.late START 10",
        "GRANT USAGE, UPDATE ON SEQUENCE app.late TO PUBLIC",
    ] {
        ok(&mut db.owner, sql).await;
    }
    // Made after the functions, by their owner: read.
    for (call, value) in calls
        .iter()
        .chain(&computed)
        .zip(["10", "11", "12", "50", "50", "51", "52", "53", "54", "1"])
    {
        assert_eq!(one(&mut db.alice, call).await, value, "{call}");
    }
    // The caller's own schema first on its path changes nothing.
    for sql in ["CREATE SCHEMA alice", "ALTER SCHEMA alice OWNER TO alice"] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.alice, "CREATE SEQUENCE alice.ids START 777").await;
    assert_eq!(one(&mut db.alice, "SELECT nx()").await, "100");
    assert_eq!(
        one(&mut db.alice, "SELECT px((random() * 0)::INT)").await,
        "101"
    );
    // The schema is dropped and a third role's is made under its name.
    ok(&mut db.owner, "DROP SEQUENCE app.late").await;
    ok(&mut db.owner, "DROP SCHEMA app").await;
    ok(&mut db.root, "CREATE ROLE mallory LOGIN").await;
    for sql in ["CREATE SCHEMA app", "ALTER SCHEMA app OWNER TO mallory"] {
        ok(&mut db.root, sql).await;
    }
    let mut mallory = open(&db.engine, "mallory").await;
    for sql in [
        "CREATE SEQUENCE app.late START 666",
        "GRANT USAGE ON SCHEMA app TO PUBLIC",
        "GRANT ALL ON SEQUENCE app.late TO PUBLIC",
    ] {
        ok(&mut mallory, sql).await;
    }
    for call in calls {
        let message = refusal(&mut db.alice, call, "42P01").await;
        assert!(message.contains("schema app"), "{call}: {message}");
    }
    for call in computed {
        let message = refusal(&mut db.alice, call, "42501").await;
        assert!(message.contains("which mallory owns"), "{call}: {message}");
    }
    assert_eq!(
        one(&mut db.alice, "SELECT nextval('app.late')").await,
        "666"
    );
}

/// A type a NusaScript declaration names, and one a cast names with the default schema, holds up
/// its drop as a type the body's expressions name does.
#[tokio::test]
async fn a_type_a_declaration_or_a_qualified_cast_names_holds_its_drop() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA ts",
        "CREATE TYPE kmood AS ENUM ('a', 'b')",
        "CREATE TYPE kpair AS (a INT, b TEXT)",
        "CREATE TYPE ts.tm AS ENUM ('x', 'y')",
        "CREATE DOMAIN kdom AS INT CHECK (VALUE > 0)",
        "CREATE FUNCTION d1() RETURNS INT LANGUAGE nusascript AS \
         $$ BEGIN DECLARE m kmood DEFAULT 'a'; RETURN 1; END $$",
        "CREATE FUNCTION d2() RETURNS INT LANGUAGE nusascript AS \
         $$ BEGIN DECLARE p kpair; RETURN 1; END $$",
        "CREATE FUNCTION d3() RETURNS INT LANGUAGE nusascript AS \
         $$ BEGIN DECLARE m ts.tm; RETURN 1; END $$",
        "CREATE FUNCTION d4() RETURNS INT LANGUAGE nusascript AS \
         $$ BEGIN DECLARE x kdom DEFAULT 5; RETURN 1; END $$",
        "CREATE FUNCTION c1() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN RETURN ('a'::public.kmood) = 'a'; END $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    for (drop, reader) in [
        ("DROP TYPE kpair", "d2()"),
        ("DROP TYPE ts.tm", "d3()"),
        ("DROP DOMAIN kdom", "d4()"),
    ] {
        let message = refusal(&mut db.root, drop, "2BP01").await;
        assert!(message.contains(reader), "{drop}: {message}");
        ok(&mut db.root, &format!("DROP FUNCTION {reader}")).await;
    }
    // Both the declaration and the cast hold the enum: dropping one function leaves the other.
    let message = refusal(&mut db.root, "DROP TYPE kmood", "2BP01").await;
    assert!(
        message.contains("d1()") || message.contains("c1()"),
        "{message}"
    );
    ok(&mut db.root, "DROP FUNCTION d1()").await;
    let message = refusal(&mut db.root, "DROP TYPE kmood", "2BP01").await;
    assert!(message.contains("c1()"), "{message}");
    ok(&mut db.root, "DROP FUNCTION c1()").await;
    for drop in [
        "DROP TYPE kmood",
        "DROP TYPE kpair",
        "DROP TYPE ts.tm",
        "DROP DOMAIN kdom",
    ] {
        ok(&mut db.root, drop).await;
    }
}

/// A sequence a view, a row-level security policy or an inlined SQL function names as a literal
/// without a schema, before any sequence of the name exists, is the definition's to resolve: once
/// one exists it is read only when the definition's owner, a superuser or the role reading owns it.
/// A third role's sequence of the name in the default schema is refused (`42501`), and the reader's
/// own of the name, first on her path, is passed over.
#[tokio::test]
async fn a_sequence_a_definition_names_before_it_exists_is_held_to_its_owner() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE mallory LOGIN").await;
    for sql in [
        "CREATE SCHEMA app",
        "ALTER SCHEMA app OWNER TO alice",
        "CREATE SCHEMA os",
        "ALTER SCHEMA os OWNER TO owner",
        "GRANT CREATE ON SCHEMA public TO alice, mallory",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "GRANT USAGE ON SCHEMA app TO PUBLIC",
        "CREATE VIEW app.v AS SELECT nextval('lseq') AS n",
        "GRANT SELECT ON app.v TO PUBLIC",
        "CREATE TABLE app.p (v INT)",
        "INSERT INTO app.p VALUES (1)",
        "ALTER TABLE app.p ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY pp ON app.p FOR SELECT USING (nextval('lseq') > 0)",
        "GRANT SELECT ON app.p TO PUBLIC",
        "CREATE FUNCTION app.nx() RETURNS BIGINT LANGUAGE sql AS $$ SELECT nextval('lseq') $$",
        "GRANT EXECUTE ON FUNCTION app.nx() TO PUBLIC",
    ] {
        ok(&mut db.alice, sql).await;
    }
    let mut mallory = open(&db.engine, "mallory").await;
    for sql in [
        "CREATE SEQUENCE public.lseq START -50 MINVALUE -1000",
        "GRANT ALL ON SEQUENCE public.lseq TO PUBLIC",
    ] {
        ok(&mut mallory, sql).await;
    }
    ok(&mut db.owner, "CREATE SEQUENCE os.lseq START 7000").await;
    let reads = [
        "SELECT n FROM app.v",
        "SELECT count(*) FROM app.p",
        "SELECT app.nx()",
    ];
    for path in ["\"$user\", public", "os, public"] {
        ok(&mut db.owner, &format!("SET search_path = {path}")).await;
        for sql in reads {
            let message = refusal(&mut db.owner, sql, "42501").await;
            assert!(message.contains("which mallory owns"), "{sql}: {message}");
        }
    }
    assert_eq!(
        one(&mut db.owner, "SELECT nextval('os.lseq')").await,
        "7000"
    );
    ok(&mut mallory, "DROP SEQUENCE public.lseq").await;
    for sql in [
        "CREATE SEQUENCE public.lseq START 7",
        "GRANT ALL ON SEQUENCE public.lseq TO PUBLIC",
    ] {
        ok(&mut db.alice, sql).await;
    }
    assert_eq!(one(&mut db.owner, "SELECT n FROM app.v").await, "7");
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM app.p").await, "1");
    assert_eq!(one(&mut db.owner, "SELECT app.nx()").await, "9");
}

/// A trigger's `WHEN` condition reads the sequences it names as the trigger's, whoever writes the
/// table. A name it writes as a literal is found when the trigger is made, through the search path
/// of the session making it, and stored with its schema (`42704` for one that does not exist then,
/// `0A000` for a literal joined to more text),
/// so the writer's search path and a sequence of the name in her schema play no part. A name it
/// computes is looked up in the default schema and read only when the table's owner, a superuser
/// or the role writing owns the sequence found; a third role's is refused (`42501`).
#[tokio::test]
async fn a_trigger_condition_reads_its_sequences_as_the_triggers() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE mallory LOGIN").await;
    for sql in [
        "CREATE SCHEMA app",
        "ALTER SCHEMA app OWNER TO alice",
        "CREATE SCHEMA os",
        "ALTER SCHEMA os OWNER TO owner",
        "GRANT CREATE ON SCHEMA public TO mallory",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "GRANT USAGE ON SCHEMA app TO PUBLIC",
        "CREATE SEQUENCE app.wseq START 10",
        "GRANT ALL ON SEQUENCE app.wseq TO PUBLIC",
        "CREATE TABLE app.log (m TEXT)",
        "GRANT INSERT ON app.log TO PUBLIC",
        "CREATE FUNCTION app.note() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO app.log VALUES (TG_NAME || ':' || NEW.id::text); RETURN NEW; END $$",
        "CREATE TABLE app.t (id INT)",
        "GRANT INSERT ON app.t TO PUBLIC",
        "SET search_path = app, public",
    ] {
        ok(&mut db.alice, sql).await;
    }
    refused(
        &mut db.alice,
        "CREATE TRIGGER late BEFORE INSERT ON app.t FOR EACH ROW \
         WHEN (nextval('nowhere') > 0) EXECUTE FUNCTION app.note()",
        "42704",
    )
    .await;
    // A literal that is only part of the name is refused rather than bound alone.
    refused(
        &mut db.alice,
        "CREATE TRIGGER part BEFORE INSERT ON app.t FOR EACH ROW \
         WHEN (nextval('ws' || 'eq') > 0) EXECUTE FUNCTION app.note()",
        "0A000",
    )
    .await;
    ok(
        &mut db.alice,
        "CREATE TRIGGER lit BEFORE INSERT ON app.t FOR EACH ROW \
         WHEN (nextval('wseq') > 0) EXECUTE FUNCTION app.note()",
    )
    .await;
    assert_eq!(
        one(
            &mut db.alice,
            "SELECT action_condition FROM information_schema.triggers WHERE trigger_name = 'lit'"
        )
        .await,
        "nextval('app.wseq') > 0"
    );
    for sql in [
        "CREATE SEQUENCE os.wseq START 5000",
        "SET search_path = os, app, public",
        "INSERT INTO app.t VALUES (1)",
    ] {
        ok(&mut db.owner, sql).await;
    }
    assert_eq!(
        one(&mut db.owner, "SELECT nextval('os.wseq')").await,
        "5000"
    );
    assert_eq!(one(&mut db.alice, "SELECT nextval('app.wseq')").await, "11");
    ok(&mut db.alice, "DROP TRIGGER lit ON app.t").await;
    // A computed name: the default schema's sequence, read on the trigger's terms.
    ok(
        &mut db.alice,
        "CREATE TRIGGER comp BEFORE INSERT ON app.t FOR EACH ROW \
         WHEN (nextval(lower('CSEQ')) > 0) EXECUTE FUNCTION app.note()",
    )
    .await;
    let mut mallory = open(&db.engine, "mallory").await;
    for sql in [
        "CREATE SEQUENCE public.cseq START 900",
        "GRANT ALL ON SEQUENCE public.cseq TO PUBLIC",
    ] {
        ok(&mut mallory, sql).await;
    }
    ok(&mut db.owner, "CREATE SEQUENCE os.cseq").await;
    let message = refusal(&mut db.owner, "INSERT INTO app.t VALUES (2)", "42501").await;
    assert!(message.contains("which mallory owns"), "{message}");
    // The role owning the sequence may write.
    ok(&mut mallory, "INSERT INTO app.t VALUES (3)").await;
    // Once the table's owner owns it, every writer may.
    ok(&mut db.root, "ALTER SEQUENCE public.cseq OWNER TO alice").await;
    ok(&mut db.owner, "INSERT INTO app.t VALUES (4)").await;
    assert_eq!(one(&mut db.owner, "SELECT nextval('os.cseq')").await, "1");
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(m, ',' ORDER BY m) FROM app.log"
        )
        .await,
        "comp:3,comp:4,lit:1"
    );
}

/// A trigger's `WHEN` condition that calls a function or reads a sequence of a schema another role
/// owns runs for every writer while that role owns the schema: the owner it had when the trigger
/// was made is noted with the condition. Once the schema is given to a third role, the condition
/// no longer reads it: its sequence is refused with `42P01`, and its function is not found
/// (`42883`), as for a routine. A `DROP` of what the condition reads is refused while the trigger
/// stands, and a literal elsewhere in the condition that spells a sequence's name holds nothing.
#[tokio::test]
async fn a_trigger_condition_reads_another_roles_schema_while_that_role_owns_it() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE carol LOGIN",
        "CREATE ROLE mallory LOGIN",
        "CREATE SCHEMA shared",
        "ALTER SCHEMA shared OWNER TO carol",
        "CREATE SCHEMA app",
        "ALTER SCHEMA app OWNER TO alice",
        "CREATE SEQUENCE public.aseq2",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut carol = open(&db.engine, "carol").await;
    for sql in [
        "GRANT USAGE ON SCHEMA shared TO PUBLIC",
        "CREATE SEQUENCE shared.ids START 100",
        "GRANT ALL ON SEQUENCE shared.ids TO PUBLIC",
        "CREATE FUNCTION shared.okf(x INT) RETURNS BOOLEAN AS $$ SELECT x > 0 $$",
        "GRANT EXECUTE ON FUNCTION shared.okf(INT) TO PUBLIC",
    ] {
        ok(&mut carol, sql).await;
    }
    for sql in [
        "GRANT USAGE ON SCHEMA app TO PUBLIC",
        "CREATE TABLE app.log (m TEXT)",
        "GRANT INSERT, SELECT ON app.log TO PUBLIC",
        "CREATE FUNCTION app.note() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO app.log VALUES (TG_NAME || ':' || NEW.id::text); RETURN NEW; END $$",
        "CREATE TABLE app.f (id INT, s TEXT)",
        "CREATE TABLE app.s (id INT)",
        "GRANT INSERT ON app.f, app.s TO PUBLIC",
        "CREATE TRIGGER wf BEFORE INSERT ON app.f FOR EACH ROW \
         WHEN (shared.okf(new.id) AND new.s <> 'aseq2') EXECUTE FUNCTION app.note()",
        "CREATE TRIGGER ws BEFORE INSERT ON app.s FOR EACH ROW \
         WHEN (nextval('shared.ids') > 0) EXECUTE FUNCTION app.note()",
    ] {
        ok(&mut db.alice, sql).await;
    }
    for (n, conn) in [&mut db.owner, &mut db.alice, &mut db.root]
        .into_iter()
        .enumerate()
    {
        ok(conn, &format!("INSERT INTO app.f VALUES ({}, 'x')", n + 1)).await;
        ok(conn, &format!("INSERT INTO app.s VALUES ({})", n + 1)).await;
    }
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(m, ',' ORDER BY m) FROM app.log"
        )
        .await,
        "wf:1,wf:2,wf:3,ws:1,ws:2,ws:3"
    );
    // What the conditions read is held; a literal that only spells a sequence's name is not.
    refused(&mut carol, "DROP FUNCTION shared.okf(INT)", "2BP01").await;
    refused(&mut carol, "DROP SEQUENCE shared.ids", "2BP01").await;
    ok(&mut db.root, "DROP SEQUENCE public.aseq2").await;
    ok(&mut db.root, "ALTER SCHEMA shared OWNER TO mallory").await;
    for conn in [&mut db.owner, &mut db.alice, &mut db.root] {
        let message = refusal(conn, "INSERT INTO app.s VALUES (9)", "42P01").await;
        assert!(message.contains("schema shared"), "{message}");
        refused(conn, "INSERT INTO app.f VALUES (9, 'x')", "42883").await;
    }
}

/// The `WHEN` conditions of triggers an earlier release made, and a SQL function it made, are
/// completed as the database opens. A sequence a condition names without a schema is bound to the
/// sequence of the table's schema, else the default schema's, and the condition is stored naming it
/// with its schema; one found in neither is left and logged. A function's body sequence named
/// without a schema that its path does not find is bound to the sequence of the function's own
/// schema, and logged. A condition calling a function or reading a sequence of another role's schema
/// keeps working for every writer, as that role still owns the schema.
#[tokio::test]
async fn conditions_an_earlier_release_made_keep_what_they_read() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier(dir.path(), "earlier_release_conditions.wal");
    for want in [
        "trigger la on app.t: its WHEN condition reads the sequence aseq as app.aseq",
        "trigger lz on app.z: its WHEN condition names the sequence zseq, found in neither app nor \
         public",
        "function app.f() reads the sequence ids it names without a schema as app.ids",
    ] {
        assert!(
            lines.iter().any(|line| line.starts_with(want)),
            "{want}: {lines:?}"
        );
    }
    assert!(
        !lines.iter().any(|line| line.contains("trigger lp ")),
        "{lines:?}"
    );
    let mut root = open(&engine, wire_session::ROOT).await;
    let mut alice = open(&engine, "alice").await;
    let mut bob = open(&engine, "bob").await;
    assert_eq!(
        one(
            &mut root,
            "SELECT string_agg(trigger_name || '=' || action_condition, ';' ORDER BY trigger_name) \
             FROM information_schema.triggers WHERE event_object_schema = 'app'"
        )
        .await,
        "la=nextval('app.aseq') > 0;lp=nextval('public.pseq') > 0;lz=nextval('zseq') > 0;\
         wf=shared.okf(new.id);ws=nextval('shared.ids') > 0"
    );
    for (n, conn) in [&mut bob, &mut alice, &mut root].into_iter().enumerate() {
        ok(conn, &format!("INSERT INTO app.t VALUES ({})", n + 2)).await;
    }
    assert_eq!(
        one(
            &mut root,
            "SELECT string_agg(m, ',' ORDER BY m) FROM app.log"
        )
        .await,
        "la:2,la:3,la:4,lp:2,lp:3,lp:4,wf:2,wf:3,wf:4,ws:2,ws:3,ws:4"
    );
    assert_eq!(one(&mut bob, "SELECT app.f()").await, "500");
    assert_eq!(one(&mut alice, "SELECT nextval('app.aseq')").await, "303");
    // The sequence `lz` names does not exist: the default schema's is read once the table's owner
    // makes it.
    refused(&mut bob, "INSERT INTO app.z VALUES (1)", "42704").await;
    ok(&mut root, "GRANT CREATE ON SCHEMA public TO alice").await;
    ok(&mut alice, "CREATE SEQUENCE public.zseq").await;
    ok(&mut alice, "GRANT ALL ON SEQUENCE public.zseq TO PUBLIC").await;
    ok(&mut bob, "INSERT INTO app.z VALUES (1)").await;
}

/// A SQL function inlined into its caller judges the sequences it calls by its own record, wherever
/// the call is reached from: a trigger condition, a NusaScript function, a trigger function or a
/// statement. So another role's helper reading the sequence of its own schema works for every
/// role, as the same helper does when it is not inlined, while a sequence a third role makes later
/// under a name the helper left unbound is still refused. A call by a literal name runs once where
/// a sequence call may, and is refused where it would run once for each row.
#[tokio::test]
async fn an_inlined_function_answers_for_its_sequences_where_it_is_reached() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE carol LOGIN",
        "CREATE ROLE mallory LOGIN",
        "CREATE SCHEMA shared",
        "ALTER SCHEMA shared OWNER TO carol",
        "CREATE SCHEMA app",
        "ALTER SCHEMA app OWNER TO alice",
        "GRANT CREATE ON SCHEMA public TO carol, mallory",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut carol = open(&db.engine, "carol").await;
    let mut mallory = open(&db.engine, "mallory").await;
    for sql in [
        "GRANT USAGE ON SCHEMA shared TO PUBLIC",
        "CREATE SEQUENCE shared.ids START 100",
        "GRANT ALL ON SEQUENCE shared.ids TO PUBLIC",
        "CREATE FUNCTION shared.next_id() RETURNS BIGINT AS $$ SELECT nextval('shared.ids') $$",
        "SET search_path = shared, public",
        "CREATE FUNCTION shared.gate(x INT) RETURNS BOOLEAN AS $$ SELECT nextval('ids') > x $$",
        "RESET search_path",
        "CREATE FUNCTION shared.late() RETURNS BIGINT AS $$ SELECT nextval('late') $$",
        "GRANT EXECUTE ON FUNCTION shared.next_id(), shared.gate(INT), shared.late() TO PUBLIC",
    ] {
        ok(&mut carol, sql).await;
    }
    for sql in [
        "GRANT USAGE ON SCHEMA app TO PUBLIC",
        "CREATE TABLE app.log (m TEXT)",
        "GRANT INSERT, SELECT ON app.log TO PUBLIC",
        "CREATE FUNCTION app.note() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO app.log VALUES (TG_NAME || ':' || NEW.id::text); RETURN NEW; END $$",
        "CREATE FUNCTION app.sn() RETURNS BIGINT LANGUAGE nusascript AS \
         $$ BEGIN RETURN shared.next_id(); END $$",
        "CREATE FUNCTION app.sl() RETURNS BIGINT LANGUAGE nusascript AS \
         $$ BEGIN RETURN shared.late(); END $$",
        "CREATE FUNCTION app.setid() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN NEW.id := NEW.id + 0 * shared.next_id(); RETURN NEW; END $$",
        "GRANT EXECUTE ON FUNCTION app.sn(), app.sl() TO PUBLIC",
        "CREATE TABLE app.w (id INT)",
        "CREATE TABLE app.g (id INT)",
        "CREATE TABLE app.a (id INT)",
        "GRANT INSERT ON app.w, app.g, app.a TO PUBLIC",
        "CREATE TRIGGER w BEFORE INSERT ON app.w FOR EACH ROW WHEN (shared.next_id() > 0) \
         EXECUTE FUNCTION app.note()",
        "CREATE TRIGGER g BEFORE INSERT ON app.g FOR EACH ROW WHEN (shared.gate(new.id)) \
         EXECUTE FUNCTION app.note()",
        "CREATE TRIGGER a BEFORE INSERT ON app.a FOR EACH ROW EXECUTE FUNCTION app.setid()",
    ] {
        ok(&mut db.alice, sql).await;
    }
    for (n, conn) in [&mut db.owner, &mut db.alice, &mut db.root]
        .into_iter()
        .enumerate()
    {
        for table in ["w", "g", "a"] {
            ok(conn, &format!("INSERT INTO app.{table} VALUES ({})", n + 1)).await;
        }
        let value: i64 = one(conn, "SELECT app.sn()").await.parse().unwrap();
        assert!(value >= 100, "{value}");
    }
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(m, ',' ORDER BY m) FROM app.log"
        )
        .await,
        "g:1,g:2,g:3,w:1,w:2,w:3"
    );
    // Each call took one value: three writes to each of three tables and three calls.
    assert_eq!(one(&mut carol, "SELECT nextval('shared.ids')").await, "112");
    // A sequence made later under the name the helper left unbound is not one its record keeps.
    ok(&mut mallory, "CREATE SEQUENCE public.late START 9000").await;
    ok(&mut mallory, "GRANT ALL ON SEQUENCE public.late TO PUBLIC").await;
    for conn in [&mut db.owner, &mut db.alice] {
        let message = refusal(conn, "SELECT app.sl()", "42501").await;
        assert!(message.contains("public.late"), "{message}");
    }
    // A call by a literal name is still refused where it would run for each row.
    ok(&mut db.alice, "CREATE TABLE app.r (v INT)").await;
    ok(&mut db.alice, "INSERT INTO app.r VALUES (1), (2)").await;
    refused(
        &mut db.alice,
        "SELECT shared.next_id() + v FROM app.r",
        "0A000",
    )
    .await;
}

/// The engine over `path`, opened as the server opens it.
fn reopened(path: &Path) -> Arc<dyn StorageEngine> {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(path).expect("open"));
    open_as_the_server_does(&*engine);
    engine
}

/// Wait for the sessions over `engine` to let go of it, so that it can be opened again.
async fn let_go(engine: Arc<dyn StorageEngine>) {
    for _ in 0..500 {
        if Arc::strong_count(&engine) == 1 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("a session did not end");
}

/// A routine or trigger that noted a role as the owner of a schema it reads still reads it once the
/// role is renamed, also after a restart: the record notes the role under its new name. A new role
/// given the old name is another role, so a schema given to it is read no more.
#[tokio::test]
async fn a_renamed_owner_is_still_the_owner_a_record_noted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    let engine = reopened(&path);
    let mut root = open(&engine, wire_session::ROOT).await;
    for sql in [
        "CREATE ROLE alice LOGIN",
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE carol LOGIN",
        "CREATE SCHEMA shared",
        "ALTER SCHEMA shared OWNER TO carol",
        "CREATE SCHEMA app",
        "ALTER SCHEMA app OWNER TO alice",
    ] {
        ok(&mut root, sql).await;
    }
    let mut carol = open(&engine, "carol").await;
    for sql in [
        "GRANT USAGE ON SCHEMA shared TO PUBLIC",
        "CREATE SEQUENCE shared.ids",
        "GRANT ALL ON SEQUENCE shared.ids TO PUBLIC",
        "CREATE FUNCTION shared.okf(x INT) RETURNS BOOLEAN AS $$ SELECT x > 0 $$",
        "GRANT EXECUTE ON FUNCTION shared.okf(INT) TO PUBLIC",
    ] {
        ok(&mut carol, sql).await;
    }
    let mut alice = open(&engine, "alice").await;
    for sql in [
        "GRANT USAGE ON SCHEMA app TO PUBLIC",
        "CREATE TABLE app.log (m TEXT)",
        "GRANT INSERT ON app.log TO PUBLIC",
        "CREATE FUNCTION app.note() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO app.log VALUES (TG_NAME); RETURN NEW; END $$",
        "CREATE FUNCTION app.r() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN RETURN shared.okf(1) AND nextval('shared.ids') > 0; END $$",
        "GRANT EXECUTE ON FUNCTION app.r() TO PUBLIC",
        "CREATE TABLE app.t (id INT)",
        "GRANT INSERT ON app.t TO PUBLIC",
        "CREATE TRIGGER wf BEFORE INSERT ON app.t FOR EACH ROW WHEN (shared.okf(new.id)) \
         EXECUTE FUNCTION app.note()",
        "CREATE TRIGGER ws BEFORE INSERT ON app.t FOR EACH ROW WHEN (nextval('shared.ids') > 0) \
         EXECUTE FUNCTION app.note()",
    ] {
        ok(&mut alice, sql).await;
    }
    let mut bob = open(&engine, "bob").await;
    ok(&mut bob, "INSERT INTO app.t VALUES (1)").await;
    ok(&mut root, "ALTER ROLE carol RENAME TO carol2").await;
    for conn in [&mut bob, &mut alice, &mut root] {
        assert_eq!(one(conn, "SELECT app.r()").await, "true");
        ok(conn, "INSERT INTO app.t VALUES (2)").await;
    }
    // A new role of the old name is not the one the records noted.
    ok(&mut root, "CREATE ROLE carol LOGIN").await;
    ok(&mut root, "ALTER SCHEMA shared OWNER TO carol").await;
    refused(&mut bob, "SELECT app.r()", "42883").await;
    refused(&mut bob, "INSERT INTO app.t VALUES (3)", "42883").await;
    ok(&mut root, "ALTER SCHEMA shared OWNER TO carol2").await;
    drop((root, carol, alice, bob));
    let_go(engine).await;
    let engine = reopened(&path);
    let mut bob = open(&engine, "bob").await;
    assert_eq!(one(&mut bob, "SELECT app.r()").await, "true");
    ok(&mut bob, "INSERT INTO app.t VALUES (4)").await;
    let mut root = open(&engine, wire_session::ROOT).await;
    assert_eq!(
        one(
            &mut root,
            "SELECT string_agg(m, ',' ORDER BY m) FROM app.log"
        )
        .await,
        "wf,wf,wf,wf,wf,ws,ws,ws,ws,ws"
    );
}

/// A routine body or trigger condition an earlier release made whose unqualified sequence the
/// upgrade binds to one of the table's or routine's own schema that another role made is listed in
/// `information_schema.nusadb_routine_foreign_reads`, with the kind of object it is, and the line
/// logged for it names that role. It keeps reading the sequence, as it did before the upgrade; one
/// its owner made is neither listed nor named.
#[tokio::test]
async fn an_upgrade_binding_to_another_roles_sequence_is_listed_for_review() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier(dir.path(), "earlier_release_foreign_sequences.wal");
    for want in [
        "trigger ta on app.t: its WHEN condition reads the sequence mapp as app.mapp, which \
         mallory owns, not the owner of the table",
        "function app.f() reads the sequence ids it names without a schema as app.ids, the one of \
         its own schema, which mallory owns",
        "function app.h() reads the sequence ids it names without a schema as app.ids, the one of \
         its own schema, which mallory owns",
    ] {
        assert!(
            lines.iter().any(|line| line.starts_with(want)),
            "{want}: {lines:?}"
        );
    }
    for quiet in ["trigger tb ", "function app.o()"] {
        assert!(
            !lines
                .iter()
                .any(|line| line.contains(quiet) && line.contains("owns")),
            "{quiet}: {lines:?}"
        );
    }
    let mut root = open(&engine, wire_session::ROOT).await;
    assert_eq!(
        one(
            &mut root,
            "SELECT string_agg(routine_type || ' ' || routine_name || ' ' || \
             coalesce(table_name, '-') || ' ' || reads, '; ' ORDER BY routine_name) \
             FROM information_schema.nusadb_routine_foreign_reads"
        )
        .await,
        "FUNCTION f - sequence app.ids; FUNCTION h - sequence app.ids; \
         TRIGGER ta t sequence app.mapp"
    );
    let mut alice = open(&engine, "alice").await;
    let mut bob = open(&engine, "bob").await;
    assert_eq!(
        one(
            &mut alice,
            "SELECT count(*) FROM information_schema.nusadb_routine_foreign_reads"
        )
        .await,
        "3"
    );
    assert_eq!(
        one(
            &mut bob,
            "SELECT count(*) FROM information_schema.nusadb_routine_foreign_reads"
        )
        .await,
        "0"
    );
    ok(&mut bob, "INSERT INTO app.t VALUES (2)").await;
    assert_eq!(
        one(
            &mut bob,
            "SELECT app.f() || ',' || app.h() || ',' || app.o()"
        )
        .await,
        // A sequence goes on past the values the earlier release had set aside.
        "7132,7133,9033"
    );
    assert_eq!(
        one(
            &mut root,
            "SELECT string_agg(m, ',' ORDER BY m) FROM app.log"
        )
        .await,
        "ta:1,ta:2,tb:1,tb:2"
    );
}
