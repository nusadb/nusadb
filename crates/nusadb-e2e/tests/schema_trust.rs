//! A routine or a trigger never reads or writes a schema that another role made under a name it
//! names, whether it was made by this release or an earlier one; one an earlier release made that
//! reads an object dropped before the upgrade binds a new object of the name only when its owner
//! can vouch for it; a `DROP` never drops a definition it
//! only finds by text; and a definition being made and a drop of what it reads never both commit.
//!
//! Each engine over a fixture is first given what the server does as it opens a database
//! ([`open_as_the_server_does`]). The fixture `dropped_schema_readers.wal` is the log of a data
//! directory the release before this one wrote. Each schema named below was dropped with `CASCADE`
//! at the end, which that release allowed under the routines and triggers that read it:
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
//!
//! The fixture `earlier_release_routines.wal` is the log of another data directory that release
//! wrote, with the roles `bob`, `alice` (`CREATEDB`), `carol`, `appowner` and `auditor`, and:
//!
//! - `secq`, `secc`, `secs`, `secp` and `secfc`, each holding two rows readable by `bob` under a
//!   policy `p_<table>` that calls `qallowed()`, `callowed()`, `sallowed()`, `pallowed()` and `fc()`;
//! - `qallowed()` (NusaScript) reading `qapp.flags` after a comment holding a double quote,
//!   `callowed()` (SQL) reading `capp /* x */ .flags`, `sallowed()` (SQL) reading `sapp.flags`
//!   after a string literal holding a double quote, and `nc()` (NusaScript) reading
//!   `ncs /* c */ .flags`, each `flags` holding `false`; the schemas were dropped with `CASCADE`;
//! - `pallowed()` (NusaScript) reading `gatepub` unqualified, a table of the default schema dropped
//!   at the end;
//! - `gx (i)`, `gy (i)` and `gatec (open)`, readable by `bob`, `gatec` holding `false`, and `fc()`
//!   (NusaScript) reading `FROM gx JOIN gy ON gx.i = gy.i, gatec`;
//! - `orders (id)`, into which `bob` may insert, with the trigger `t_audit` writing into
//!   `ops /* c */ .audit`; `ops` was dropped with `CASCADE`;
//! - `inner_n()` counting `gy`, `outer_n()` adding `inner_n()` to the count of `gx`, and the
//!   procedure `cte_p()` copying `gx` into `gy` through a common table expression;
//! - the schema `app2` owned by `appowner`, with `items (id)` holding one row, readable by `carol`;
//!   the schema `audit` owned by `auditor`, with `log (id)` holding that row's id, into which
//!   `appowner` may insert; `item_count()` (the superuser's) and `carol_items()` (`carol`'s)
//!   counting `app2.items`, and `appowner`'s trigger `trg_audit` on `app2.items` writing each new
//!   id into `audit.log`;
//! - a schema whose name is a NUL followed by `old`.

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
use wire_session::{Db, ok, one, open, open_as_the_server_does, refusal, refused, run, session};

/// The engine over a copy of the fixture `name` in `dir`, opened as the server opens it, with the
/// lines it logged.
fn fixture_engine(dir: &Path, name: &str) -> (Arc<dyn StorageEngine>, Vec<String>) {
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

/// The engine over a copy of `dropped_schema_readers.wal` in `dir`, opened as the server opens it.
fn legacy_engine(dir: &Path) -> Arc<dyn StorageEngine> {
    fixture_engine(dir, "dropped_schema_readers.wal").0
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

/// A routine or trigger the earlier release made that reads a table dropped before the upgrade is
/// not frozen, but a call or firing that finds a schema another role made under the name since is
/// refused with `42P01`, naming the routine and the schema, so `bob` sees no row through the policy
/// and writes nothing into the tables `alice` makes under the names. Once the schema and the table
/// are the routine's owner's, the table is read. A second open finds nothing more to do.
#[tokio::test]
async fn routines_and_triggers_an_earlier_release_made_over_a_dropped_schema_bind_only_vouched_objects()
 {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = fixture_engine(dir.path(), "dropped_schema_readers.wal");
    for routine in ["nallowed()", "fallowed()", "t_audit", "t_clog"] {
        assert!(!lines.iter().any(|l| l.contains(routine)), "{lines:?}");
    }
    assert!(open_as_the_server_does(&*engine).is_empty());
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
    assert!(
        message.contains("schema napp is not one function nallowed() was created over"),
        "{message}"
    );
    let message = refusal(&mut bob, "SELECT fallowed()", "42P01").await;
    assert!(message.contains("schema fapp"), "{message}");
    let message = refusal(&mut bob, "INSERT INTO orders VALUES (1)", "42P01").await;
    assert!(
        message.contains("schema ops") && message.contains("trigger t_audit on orders"),
        "{message}"
    );
    refused(&mut bob, "INSERT INTO calls VALUES (1)", "42P01").await;
    assert_eq!(one(&mut alice, "SELECT count(*) FROM ops.audit").await, "0");
    assert_eq!(
        one(&mut alice, "SELECT count(*) FROM clog.audit").await,
        "0"
    );
    assert!(
        ok(
            &mut root,
            "SELECT routine_name FROM information_schema.nusadb_frozen_routines"
        )
        .await
        .is_empty()
    );

    // Given to the superuser, who owns the routines and the tables of the triggers, the schemas
    // are no longer refused, but owning a schema vouches for nothing in it: the tables `alice`
    // made there are refused until the superuser owns them too.
    for schema in ["napp", "fapp", "ops"] {
        ok(
            &mut root,
            &format!("ALTER SCHEMA {schema} OWNER TO \"nusadb-root\""),
        )
        .await;
    }
    let message = refusal(&mut bob, "SELECT fallowed()", "42501").await;
    assert!(
        message.contains("fapp.flags") && message.contains("alice"),
        "{message}"
    );
    refused(&mut bob, "INSERT INTO orders VALUES (1)", "42501").await;
    for table in ["napp.flags", "fapp.flags", "ops.audit"] {
        ok(
            &mut root,
            &format!("ALTER TABLE {table} OWNER TO \"nusadb-root\""),
        )
        .await;
    }
    assert_eq!(one(&mut bob, "SELECT count(*) FROM secn").await, "2");
    assert_eq!(one(&mut bob, "SELECT fallowed()").await, "true");
    ok(&mut bob, "INSERT INTO orders VALUES (1)").await;
    assert_eq!(one(&mut root, "SELECT count(*) FROM ops.audit").await, "1");
    refused(&mut bob, "INSERT INTO calls VALUES (1)", "42P01").await;
}

/// Text that only spells a table's name, in a string literal or as a column, holds nothing up. A
/// trigger or routine the earlier release made reads, from its first open by this release, the
/// tables its names resolved to then: a drop of one is refused, and `CASCADE` drops such a trigger
/// but never a routine.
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
    let message = refusal(&mut root, "DROP TABLE tally", "2BP01").await;
    assert!(
        message.contains("trigger t_tally on table log"),
        "{message}"
    );
    assert_eq!(
        one(
            &mut root,
            "SELECT trigger_name FROM information_schema.triggers WHERE event_object_table = 'log'"
        )
        .await,
        "t_tally"
    );
    ok(&mut root, "DROP TABLE tally CASCADE").await;
    assert!(
        ok(
            &mut root,
            "SELECT trigger_name FROM information_schema.triggers WHERE event_object_table = 'log'"
        )
        .await
        .is_empty()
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

/// The engine over a copy of `earlier_release_routines.wal` in `dir`, opened as the server opens
/// it, with the lines it logged.
fn earlier_engine(dir: &Path) -> (Arc<dyn StorageEngine>, Vec<String>) {
    fixture_engine(dir, "earlier_release_routines.wal")
}

/// A routine or trigger the earlier release made whose qualified name hides behind a comment, a
/// string literal holding a double quote, or a comment between the schema and the dot reads the
/// schema dropped before the upgrade: what `alice` makes under the name later is never read or
/// written, each call or firing refused with `42P01` naming the schema.
#[tokio::test]
async fn names_an_earlier_release_hid_behind_comments_and_quotes_read_nothing_made_later() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier_engine(dir.path());
    for routine in ["qallowed()", "callowed()", "sallowed()", "nc()", "t_audit"] {
        assert!(!lines.iter().any(|l| l.contains(routine)), "{lines:?}");
    }
    let mut root = open(&engine, "nusadb-root").await;
    let mut alice = open(&engine, "alice").await;
    let mut bob = open(&engine, "bob").await;
    for schema in ["qapp", "capp", "sapp", "ncs"] {
        plant_flags_open(&mut alice, schema).await;
    }
    plant_audit(&mut alice, "ops").await;
    let message = refusal(&mut bob, "SELECT count(*) FROM secq", "42P01").await;
    assert!(message.contains("function qallowed()"), "{message}");
    // The policies over the SQL functions were found reading a dropped schema as the database
    // opened, and grant no row; called directly, the functions are refused.
    for (table, function) in [("secc", "callowed"), ("secs", "sallowed")] {
        assert_eq!(
            one(&mut bob, &format!("SELECT count(*) FROM {table}")).await,
            "0"
        );
        let message = refusal(&mut root, &format!("SELECT {function}()"), "42P01").await;
        assert!(
            message.contains(&format!("function {function}()")),
            "{message}"
        );
    }
    refused(&mut root, "SELECT nc()", "42P01").await;
    refused(&mut bob, "INSERT INTO orders VALUES (5)", "42P01").await;
    assert_eq!(one(&mut alice, "SELECT count(*) FROM ops.audit").await, "0");
}

/// `alice` makes the schema `schema` again with `flags (open)` holding `true`, readable by `bob`.
async fn plant_flags_open(alice: &mut wire_session::Conn, schema: &str) {
    for sql in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.flags (open BOOLEAN)"),
        format!("INSERT INTO {schema}.flags VALUES (true)"),
        format!("GRANT USAGE ON SCHEMA {schema} TO bob"),
        format!("GRANT SELECT ON {schema}.flags TO bob"),
    ] {
        ok(alice, &sql).await;
    }
}

/// A routine the earlier release made that reads a table of the default schema dropped before the
/// upgrade never binds `carol`'s table of the name, though any role may make a table there: the
/// policy that calls it is refused with `42501`.
#[tokio::test]
async fn a_default_schema_table_dropped_before_the_upgrade_is_not_read_when_made_again() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier_engine(dir.path());
    assert!(!lines.iter().any(|l| l.contains("pallowed")), "{lines:?}");
    let mut root = open(&engine, "nusadb-root").await;
    let mut carol = open(&engine, "carol").await;
    let mut bob = open(&engine, "bob").await;
    for sql in [
        "CREATE TABLE public.gatepub (open BOOLEAN)",
        "INSERT INTO public.gatepub VALUES (true)",
        "GRANT SELECT ON public.gatepub TO bob",
    ] {
        ok(&mut carol, sql).await;
    }
    let message = refusal(&mut bob, "SELECT count(*) FROM secp", "42501").await;
    assert!(
        message.contains("function pallowed() reads table public.gatepub, which carol owns"),
        "{message}"
    );
    refused(&mut root, "SELECT pallowed()", "42501").await;
}

/// A table the earlier release's routine reads after a join condition in its `FROM` list is bound
/// at the upgrade like every other name it reads: dropping it is refused, `CASCADE` too, so no
/// table made later under the name is read in its place.
#[tokio::test]
async fn a_table_after_a_join_condition_is_known_to_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = earlier_engine(dir.path());
    let mut root = open(&engine, "nusadb-root").await;
    let mut bob = open(&engine, "bob").await;
    for sql in ["DROP TABLE gatec", "DROP TABLE gatec CASCADE"] {
        let message = refusal(&mut root, sql, "2BP01").await;
        assert!(message.contains("function fc()"), "{message}");
    }
    assert_eq!(one(&mut bob, "SELECT count(*) FROM secfc").await, "0");
    // A routine of the same text made now is held to the table too.
    ok(
        &mut root,
        "CREATE FUNCTION public.fc_now() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
         RETURN coalesce((SELECT bool_or(gatec.open) FROM gx JOIN gy ON gx.i = gy.i, gatec), \
         false); END $$",
    )
    .await;
    refused(&mut root, "DROP TABLE gatec", "2BP01").await;
}

/// Routines and triggers the earlier release made over schemas other roles own keep working after
/// the upgrade: the owners of those schemas then are noted. A schema given to another role since
/// is passed over, as for a routine made now.
#[tokio::test]
async fn roles_reading_each_others_schemas_keep_working_after_the_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, lines) = earlier_engine(dir.path());
    for name in [
        "item_count",
        "carol_items",
        "trg_audit",
        "outer_n",
        "inner_n",
        "cte_p",
        "fc",
    ] {
        assert!(!lines.iter().any(|l| l.contains(name)), "{lines:?}");
    }
    let mut root = open(&engine, "nusadb-root").await;
    let mut carol = open(&engine, "carol").await;
    let mut appowner = open(&engine, "appowner").await;
    let mut auditor = open(&engine, "auditor").await;
    assert_eq!(one(&mut root, "SELECT item_count()").await, "1");
    assert_eq!(one(&mut carol, "SELECT carol_items()").await, "1");
    ok(&mut appowner, "INSERT INTO app2.items VALUES (2)").await;
    assert_eq!(
        one(&mut auditor, "SELECT count(*) FROM audit.log").await,
        "2"
    );
    assert_eq!(one(&mut root, "SELECT outer_n()").await, "2");
    ok(&mut root, "CALL cte_p()").await;
    assert_eq!(one(&mut root, "SELECT count(*) FROM gy").await, "2");

    ok(&mut root, "ALTER SCHEMA audit OWNER TO carol").await;
    let message = refusal(&mut appowner, "INSERT INTO app2.items VALUES (3)", "42P01").await;
    assert!(message.contains("schema audit"), "{message}");
}

/// No new name may hold a control character: a schema named with a NUL first, which is how a
/// routine's record marks a schema it never reads, is refused, so it cannot stand in for one. A
/// name an earlier release let hold one can still be dropped.
#[tokio::test]
async fn a_name_holding_a_control_character_is_refused_and_an_old_one_can_be_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = earlier_engine(dir.path());
    let mut root = open(&engine, "nusadb-root").await;
    for sql in [
        "CREATE SCHEMA \"\u{0}app5\"",
        "CREATE TABLE \"\u{1}t\" (i INT)",
        "CREATE TABLE \"\u{0}old\".t (i INT)",
        "CREATE TABLE ab AS SELECT 1 AS \"a\nb\"",
    ] {
        refused(&mut root, sql, "42602").await;
    }
    ok(&mut root, "DROP SCHEMA \"\u{0}old\"").await;
    assert!(
        ok(
            &mut root,
            "SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT IN \
             ('public', 'information_schema', 'app2', 'audit')"
        )
        .await
        .is_empty()
    );
}

/// A routine made now names a schema behind a comment or after a quote in a comment or a literal
/// as plainly as anywhere else: a schema of the name `alice` makes later answers nothing.
#[tokio::test]
async fn a_schema_named_past_a_comment_or_a_quote_is_judged_like_any_other() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
    ok(&mut db.root, "ALTER ROLE alice CREATEDB").await;
    let mut bob = session(&db, "bob").await;
    for sql in [
        "CREATE FUNCTION public.t1() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
         -- 12\" pipe\n RETURN coalesce((SELECT bool_or(open) FROM n1.flags), false); END $$",
        "CREATE FUNCTION public.t2() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
         RETURN coalesce((SELECT bool_or(open) FROM n2 /* x */ .flags), false); END $$",
        "CREATE FUNCTION public.t3() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT '12\"' <> '' AND coalesce((SELECT bool_or(open) FROM n3.flags), false) $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    for schema in ["n1", "n2", "n3"] {
        plant_flags_open(&mut db.alice, schema).await;
    }
    for (function, schema) in [("t1", "n1"), ("t2", "n2"), ("t3", "n3")] {
        let message = refusal(&mut bob, &format!("SELECT {function}()"), "42P01").await;
        assert!(message.contains(&format!("schema {schema}")), "{message}");
    }
}

/// A routine's path schema given to another role is passed over, and that role cannot make a
/// schema whose name stands for the one passed over.
#[tokio::test]
async fn a_schema_passed_over_cannot_be_forged() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
    ok(&mut db.root, "ALTER ROLE alice CREATEDB").await;
    let mut bob = session(&db, "bob").await;
    for sql in [
        "CREATE SCHEMA app5",
        "CREATE TABLE app5.flags (open BOOLEAN)",
        "INSERT INTO app5.flags VALUES (false)",
        "GRANT USAGE ON SCHEMA app5 TO bob",
        "GRANT SELECT ON app5.flags TO bob",
        "SET search_path = app5, public",
        "CREATE FUNCTION public.f5() RETURNS BOOLEAN LANGUAGE nusascript AS $$ BEGIN \
         RETURN coalesce((SELECT bool_or(open) FROM flags), false); END $$",
        "RESET search_path",
        "CREATE TABLE sec5 (v INT)",
        "INSERT INTO sec5 VALUES (1), (2)",
        "ALTER TABLE sec5 ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p5 ON sec5 FOR SELECT USING (f5())",
        "GRANT SELECT ON sec5 TO bob",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut bob, "SELECT count(*) FROM sec5").await, "0");
    ok(&mut db.root, "ALTER SCHEMA app5 OWNER TO alice").await;
    refused(&mut bob, "SELECT count(*) FROM sec5", "42P01").await;
    refused(&mut db.alice, "CREATE SCHEMA \"\u{0}app5\"", "42602").await;
    refused(&mut bob, "SELECT count(*) FROM sec5", "42P01").await;
}
