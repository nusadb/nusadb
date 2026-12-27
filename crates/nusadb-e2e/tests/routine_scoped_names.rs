//! Every table a routine body or a trigger action names is bound when it is made, whatever comes
//! before it in the statement: a parameter, a declared variable, a loop variable, a
//! `SELECT ... INTO` target, a name it assigns to, a field of `NEW` or `OLD`, a trigger variable,
//! or a statement of an exception handler. A routine made over a table that does not exist is
//! frozen until it is replaced, so a table another role makes later under the name is never read.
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
use wire_session::{Db, ok, one, open, open_as_the_server_does, refusal, refused};

/// The engine over a copy of `earlier_release_scoped_names.wal` in `dir`, opened as the server
/// opens it, with the lines it logged.
fn earlier_engine(dir: &Path) -> (Arc<dyn StorageEngine>, Vec<String>) {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/earlier_release_scoped_names.wal"),
        &wal,
    )
    .expect("copy the fixture");
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&wal).expect("open"));
    let lines = open_as_the_server_does(&*engine);
    (engine, lines)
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

/// A routine or trigger made over a table that does not exist yet is frozen: it never reads one
/// another role makes under the name later, and it works once replaced after the table exists. A
/// body that makes the table it reads is not frozen.
#[tokio::test]
async fn a_routine_made_over_a_missing_table_is_frozen_until_replaced() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE FUNCTION later() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT count(*) FROM latert) $$",
        "CREATE FUNCTION later_ns(p INT) RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         RETURN p + (SELECT count(*) FROM latert); END $$",
        "GRANT EXECUTE ON FUNCTION later() TO alice",
        "CREATE FUNCTION mkwork() RETURNS BIGINT LANGUAGE nusascript AS $$ BEGIN \
         CREATE TABLE IF NOT EXISTS workt (x INT); INSERT INTO workt VALUES (1); \
         RETURN (SELECT count(*) FROM workt); END $$",
        "CREATE TABLE src (v INT)",
        "CREATE TRIGGER src_t AFTER INSERT ON src FOR EACH ROW INSERT INTO sinkt VALUES (NEW.v)",
    ] {
        ok(&mut db.root, sql).await;
    }
    let message = refusal(&mut db.root, "SELECT later()", "42P01").await;
    assert!(message.contains("latert"), "{message}");
    refused(&mut db.root, "SELECT later_ns(1)", "42P01").await;
    assert_eq!(one(&mut db.root, "SELECT mkwork()").await, "1");
    let frozen = ok(
        &mut db.root,
        "SELECT routine_name FROM information_schema.nusadb_frozen_routines ORDER BY 1",
    )
    .await;
    let names: Vec<_> = frozen.iter().map(|r| r[0].clone().unwrap()).collect();
    assert_eq!(names, ["later", "later_ns", "src_t"]);
    // Another role makes the table: the routines still refuse, and never read it.
    ok(&mut db.alice, "CREATE TABLE public.latert (v INT)").await;
    ok(
        &mut db.alice,
        "INSERT INTO public.latert VALUES (1), (2), (3)",
    )
    .await;
    ok(&mut db.alice, "GRANT SELECT ON public.latert TO PUBLIC").await;
    ok(&mut db.alice, "CREATE TABLE public.sinkt (v INT)").await;
    ok(&mut db.alice, "GRANT INSERT ON public.sinkt TO PUBLIC").await;
    refused(&mut db.alice, "SELECT later()", "42P01").await;
    refused(&mut db.root, "INSERT INTO src VALUES (1)", "42P01").await;
    // Replaced once the table exists, it reads it.
    ok(
        &mut db.root,
        "CREATE OR REPLACE FUNCTION later() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT count(*) FROM latert) $$",
    )
    .await;
    assert_eq!(one(&mut db.alice, "SELECT later()").await, "3");
}

/// A routine an earlier release made that reads a dropped table after a parameter, a declared
/// variable or a field of `NEW` is frozen as the database first opens, so a table another role
/// makes under the name is never read. One that makes the table it reads is not.
#[tokio::test]
async fn an_earlier_routine_reading_a_dropped_table_after_a_scoped_name_is_frozen() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier_engine(dir.path());
    for routine in ["pgate()", "dgate()", "tf()"] {
        assert!(
            lines.iter().any(|l| l.contains(routine)),
            "{routine} not logged: {lines:?}"
        );
    }
    assert!(!lines.iter().any(|l| l.contains("mkwork")), "{lines:?}");
    let mut root = open(&engine, "nusadb-root").await;
    let mut carol = open(&engine, "carol").await;
    let mut bob = open(&engine, "bob").await;
    for sql in [
        "CREATE TABLE public.gatep (open BOOLEAN)",
        "INSERT INTO public.gatep VALUES (true)",
        "GRANT SELECT ON public.gatep TO bob",
        "CREATE TABLE public.gated (open BOOLEAN)",
        "INSERT INTO public.gated VALUES (true)",
        "GRANT SELECT ON public.gated TO PUBLIC",
        "CREATE TABLE public.gonet (v INT)",
        "INSERT INTO public.gonet VALUES (1)",
        "GRANT SELECT ON public.gonet TO PUBLIC",
    ] {
        ok(&mut carol, sql).await;
    }
    refused(&mut bob, "SELECT count(*) FROM secb", "42P01").await;
    refused(&mut root, "SELECT dgate()", "42P01").await;
    refused(&mut bob, "INSERT INTO src VALUES (5)", "42P01").await;
    assert_eq!(one(&mut root, "SELECT count(*) FROM sink").await, "0");
    assert_eq!(one(&mut root, "SELECT mkwork()").await, "1");
}

/// A routine an earlier release made whose unqualified name resolves, as the database first opens,
/// to a table neither its owner nor a superuser owns is frozen, so it neither reads nor writes
/// that table for its callers. A routine reading a table its owner owns keeps working.
#[tokio::test]
async fn an_earlier_routine_reading_another_roles_table_by_an_unqualified_name_is_frozen() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier_engine(dir.path());
    for routine in ["getcfg()", "putcfg()"] {
        assert!(
            lines
                .iter()
                .any(|l| l.contains(routine) && l.contains("public.cfg")),
            "{routine} not logged: {lines:?}"
        );
    }
    let mut root = open(&engine, "nusadb-root").await;
    let mut bob = open(&engine, "bob").await;
    let mut mallory = open(&engine, "mallory").await;
    ok(&mut bob, "SET search_path = app, public").await;
    let message = refusal(&mut bob, "SELECT getcfg()", "42501").await;
    assert!(message.contains("public.cfg"), "{message}");
    refused(&mut bob, "SELECT putcfg('bob')", "42501").await;
    refused(&mut root, "SELECT putcfg('root')", "42501").await;
    assert_eq!(
        one(&mut mallory, "SELECT count(*) FROM public.cfg").await,
        "1"
    );
    assert_eq!(one(&mut bob, "SELECT getok()").await, "root");
    let mut carol = open(&engine, "carol").await;
    assert_eq!(one(&mut carol, "SELECT getcarol()").await, "carol");
    let reasons = ok(
        &mut root,
        "SELECT routine_name, reason FROM information_schema.nusadb_frozen_routines \
         WHERE routine_name IN ('getcfg', 'putcfg') ORDER BY 1",
    )
    .await;
    assert_eq!(reasons.len(), 2, "{reasons:?}");
    // Replaced under the path it is meant to use, it reads `app.cfg`.
    ok(&mut root, "SET search_path = app").await;
    ok(
        &mut root,
        "CREATE OR REPLACE FUNCTION public.getcfg() RETURNS TEXT LANGUAGE sql AS \
         $$ SELECT (SELECT v FROM cfg LIMIT 1) $$",
    )
    .await;
    ok(&mut bob, "RESET search_path").await;
    assert_eq!(one(&mut bob, "SELECT getcfg()").await, "app");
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
