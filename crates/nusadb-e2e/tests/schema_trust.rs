//! A routine or a trigger never reads or writes a schema that another role made under a name it
//! names, whether it was made by this release or an earlier one; a `DROP` never drops a definition
//! it only finds by text; and a definition being made and a drop of what it reads never both
//! commit.
//!
//! The fixture `dropped_schema_readers.wal` is the log of a data directory the release before this
//! one wrote. Each schema named below was dropped with `CASCADE` at the end, which that release
//! allowed under the routines and triggers that read it:
//!
//! - the roles `bob` and `alice` (`CREATEDB`);
//! - `secrets`, `notes` and `memos`, each holding two rows readable by `bob` under row-level
//!   security, with the policies `gate` (over `app.flags`), `notes_gate` (over `gone`, dropped)
//!   and `kept` (over `switch`, which holds `true`);
//! - `secn (id)`, two rows readable by `bob` under the policy `pn`, `USING (nallowed())`, where the
//!   NusaScript function `nallowed()` reads `napp.flags`, which held `false`;
//! - the SQL function `fallowed()` reading `fapp.flags`, which held `false`;
//! - `orders (id)`, into which `bob` may insert, with the trigger `t_audit` writing each new id into
//!   `ops.audit`, and `calls (id)` the same, whose trigger `t_clog` writes into `clog.audit`, a
//!   schema that never existed;
//! - `status (s)`, `jobs (id, status)` and `log (id)`, with the trigger `jt` on `jobs` running
//!   `UPDATE log SET id = id WHERE NEW.status = 'status'`, the NusaScript function `label(x)`
//!   returning `'status: ' || x`, and the SQL function `job_states()` counting `status` of `jobs`;
//! - `items (x)` read by the NusaScript function `n_items()`, and `tally (x)`, into which the
//!   trigger `t_tally` on `log` writes, both by unqualified names.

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
use wire_session::{Db, ok, one, open, refusal, refused, run, session};

/// The engine over a copy of the fixture's log in `dir`.
fn legacy_engine(dir: &Path) -> Arc<dyn StorageEngine> {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dropped_schema_readers.wal"),
        &wal,
    )
    .expect("copy the fixture");
    Arc::new(BtreeEngine::open(&wal).expect("open the engine"))
}

/// `alice` makes the schema `schema` again with `flags (on_)` holding `true`, readable by `bob`.
async fn plant_flags(alice: &mut wire_session::Conn, schema: &str) {
    for sql in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.flags (on_ BOOLEAN)"),
        format!("INSERT INTO {schema}.flags VALUES (true)"),
        format!("GRANT USAGE ON SCHEMA {schema} TO bob"),
        format!("GRANT SELECT ON {schema}.flags TO bob"),
    ] {
        ok(alice, &sql).await;
    }
}

/// `alice` makes the schema `schema` again with `audit (id)`, into which `bob` may insert.
async fn plant_audit(alice: &mut wire_session::Conn, schema: &str) {
    for sql in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.audit (id INT)"),
        format!("GRANT USAGE ON SCHEMA {schema} TO bob"),
        format!("GRANT INSERT ON {schema}.audit TO bob"),
    ] {
        ok(alice, &sql).await;
    }
}

/// A routine or trigger the earlier release made keeps no record of the owners of the schemas it
/// names. After the upgrade such a schema answers it only while its owner (the table's owner, for
/// a trigger) or a superuser owns it: schemas `alice` makes again under the names are refused with
/// `42P01`, so `bob` sees no row through the policy and writes nothing into `alice`'s tables.
/// Replacing the routine notes the owners as they are then.
#[tokio::test]
async fn routines_and_triggers_an_earlier_release_made_pass_over_a_schema_made_again() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, "nusadb-root").await;
    let mut alice = open(&engine, "alice").await;
    let mut bob = open(&engine, "bob").await;
    for schema in ["napp", "fapp"] {
        plant_flags(&mut alice, schema).await;
    }
    for schema in ["ops", "clog"] {
        plant_audit(&mut alice, schema).await;
    }

    let message = refusal(&mut bob, "SELECT count(*) FROM secn", "42P01").await;
    assert!(message.contains("schema napp"), "{message}");
    let message = refusal(&mut bob, "SELECT fallowed()", "42P01").await;
    assert!(message.contains("schema fapp"), "{message}");
    let message = refusal(&mut bob, "INSERT INTO orders VALUES (1)", "42P01").await;
    assert!(message.contains("trigger t_audit"), "{message}");
    refused(&mut bob, "INSERT INTO calls VALUES (1)", "42P01").await;
    assert_eq!(one(&mut alice, "SELECT count(*) FROM ops.audit").await, "0");
    assert_eq!(
        one(&mut alice, "SELECT count(*) FROM clog.audit").await,
        "0"
    );

    // The superuser replaces the function over the schema as it is now.
    ok(
        &mut root,
        "CREATE OR REPLACE FUNCTION public.fallowed() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT coalesce((SELECT bool_or(on_) FROM fapp.flags), false) $$",
    )
    .await;
    assert_eq!(one(&mut bob, "SELECT fallowed()").await, "true");
}

/// Text that only spells a table's name, in a string literal or as a column, holds nothing up. An
/// unqualified name in a trigger or routine the earlier release made refuses the drop, and
/// `CASCADE` never drops a trigger found only by its text.
#[tokio::test]
async fn a_definition_found_only_by_its_text_is_never_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, "nusadb-root").await;

    ok(&mut root, "DROP TABLE status").await;
    assert_eq!(
        one(
            &mut root,
            "SELECT trigger_name FROM information_schema.triggers WHERE event_object_table = 'jobs'"
        )
        .await,
        "jt"
    );
    for sql in ["DROP TABLE tally", "DROP TABLE tally CASCADE"] {
        let message = refusal(&mut root, sql, "2BP01").await;
        assert!(
            message.contains("trigger t_tally on table log names it in its text"),
            "{message}"
        );
    }
    assert_eq!(
        one(
            &mut root,
            "SELECT trigger_name FROM information_schema.triggers WHERE event_object_table = 'log'"
        )
        .await,
        "t_tally"
    );
    let message = refusal(&mut root, "DROP TABLE items CASCADE", "2BP01").await;
    assert!(message.contains("function n_items()"), "{message}");

    // A routine made now: its string literals and comments spell nothing.
    for sql in [
        "CREATE TABLE zone (z INT)",
        "CREATE FUNCTION public.zone_label(x TEXT) RETURNS TEXT LANGUAGE nusascript AS \
         $$ BEGIN -- zone\n RETURN 'zone: ' || x; END $$",
        "CREATE TRIGGER zt AFTER INSERT ON jobs FOR EACH ROW \
         UPDATE log SET id = id WHERE NEW.status = 'public.zone'",
        "DROP TABLE zone",
    ] {
        ok(&mut root, sql).await;
    }
    assert_eq!(
        one(
            &mut root,
            "SELECT count(*) FROM information_schema.triggers WHERE trigger_name = 'zt'"
        )
        .await,
        "1"
    );
}

/// A schema a routine or trigger names that did not exist when it was made answers it only while
/// its owner (the table's owner, for a trigger) or a superuser owns it: one `alice` makes later is
/// refused.
#[tokio::test]
async fn a_schema_made_after_the_routine_by_another_role_answers_nothing() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
    ok(&mut db.root, "ALTER ROLE alice CREATEDB").await;
    let mut bob = session(&db, "bob").await;
    for sql in [
        "CREATE TABLE public.ct (id INT)",
        "GRANT INSERT ON public.ct TO bob",
        "CREATE TRIGGER ct_t AFTER INSERT ON public.ct FOR EACH ROW \
         INSERT INTO clog.audit VALUES (NEW.id)",
        "CREATE FUNCTION public.later_open() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN RETURN coalesce((SELECT bool_or(on_) FROM later.flags), false); END $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    plant_audit(&mut db.alice, "clog").await;
    plant_flags(&mut db.alice, "later").await;

    let message = refusal(&mut bob, "INSERT INTO ct VALUES (1)", "42P01").await;
    assert!(message.contains("schema clog"), "{message}");
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM clog.audit").await,
        "0"
    );
    let message = refusal(&mut bob, "SELECT later_open()", "42P01").await;
    assert!(message.contains("schema later"), "{message}");

    // A schema the superuser makes is the superuser's to give.
    for sql in [
        "CREATE SCHEMA rlog",
        "CREATE TABLE rlog.audit (id INT)",
        "CREATE TABLE public.rt (id INT)",
        "CREATE TRIGGER rt_t AFTER INSERT ON public.rt FOR EACH ROW \
         INSERT INTO rlog.audit VALUES (NEW.id)",
        "DROP TRIGGER rt_t ON public.rt",
        "DROP SCHEMA rlog CASCADE",
        "CREATE TRIGGER rt_t AFTER INSERT ON public.rt FOR EACH ROW \
         INSERT INTO rlog.audit VALUES (NEW.id)",
        "CREATE SCHEMA rlog",
        "CREATE TABLE rlog.audit (id INT)",
        "INSERT INTO public.rt VALUES (1)",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM rlog.audit").await,
        "1"
    );
}

/// A policy or routine being made holds what it reads until its transaction ends: a drop of it in
/// another transaction at the same time fails with `40001`, whichever of the two comes second, so
/// no definition is left over an object dropped beside its making.
#[tokio::test]
async fn a_definition_and_a_drop_of_what_it_reads_never_both_commit() {
    let db = Db::new().await;
    let mut a = session(&db, "nusadb-root").await;
    let mut b = session(&db, "nusadb-root").await;
    for n in 1..=5 {
        for sql in [
            format!("CREATE SCHEMA a{n}"),
            format!("CREATE TABLE a{n}.flags (open BOOLEAN)"),
            format!("CREATE TABLE s{n} (v INT)"),
            format!("ALTER TABLE s{n} ENABLE ROW LEVEL SECURITY"),
        ] {
            ok(&mut a, &sql).await;
        }
    }
    let policy = |n: u32| {
        format!(
            "CREATE POLICY p{n} ON s{n} FOR SELECT USING ((SELECT open FROM a{n}.flags LIMIT 1))"
        )
    };
    let function = |n: u32| {
        format!(
            "CREATE FUNCTION public.f{n}() RETURNS BOOLEAN LANGUAGE nusascript AS \
             $$ BEGIN RETURN coalesce((SELECT bool_or(open) FROM a{n}.flags), false); END $$"
        )
    };

    // The drop first: the policy is refused.
    ok(&mut a, "BEGIN").await;
    ok(&mut a, "DROP SCHEMA a1 CASCADE").await;
    ok(&mut b, "BEGIN").await;
    refused(&mut b, &policy(1), "40001").await;
    ok(&mut a, "COMMIT").await;
    let _ = run(&mut b, "ROLLBACK").await;

    // The policy first: the drop is refused.
    ok(&mut b, "BEGIN").await;
    ok(&mut b, &policy(2)).await;
    ok(&mut a, "BEGIN").await;
    refused(&mut a, "DROP SCHEMA a2 CASCADE", "40001").await;
    let _ = run(&mut a, "ROLLBACK").await;
    ok(&mut b, "COMMIT").await;

    // The same for a function, and for a table dropped alone.
    ok(&mut b, "BEGIN").await;
    ok(&mut b, &function(3)).await;
    ok(&mut a, "BEGIN").await;
    refused(&mut a, "DROP SCHEMA a3 CASCADE", "40001").await;
    let _ = run(&mut a, "ROLLBACK").await;
    ok(&mut b, "COMMIT").await;

    ok(&mut a, "BEGIN").await;
    ok(&mut a, "DROP TABLE a4.flags").await;
    ok(&mut b, "BEGIN").await;
    refused(&mut b, &function(4), "40001").await;
    ok(&mut a, "COMMIT").await;
    let _ = run(&mut b, "ROLLBACK").await;

    // A drop that committed after the other transaction's snapshot was taken is found too.
    ok(&mut b, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
    ok(&mut b, "SELECT count(*) FROM a5.flags").await;
    ok(&mut a, "DROP SCHEMA a5 CASCADE").await;
    assert!(run(&mut b, &policy(5)).await.is_err());
    let _ = run(&mut b, "ROLLBACK").await;

    assert_eq!(
        one(
            &mut a,
            "SELECT policy_name FROM information_schema.nusadb_policies"
        )
        .await,
        "p2"
    );
}
