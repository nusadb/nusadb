//! A `DROP` never leaves a policy, a trigger, a view or a routine reading a name whose object is
//! gone, where an object made later under the name, by whoever makes it, would answer it.
//!
//! A policy or a trigger of another table that reads a dropped relation refuses the drop, and goes
//! with it under `CASCADE`. A routine whose body reads a dropped object refuses the drop either way.
//! A view, a policy, a trigger or a routine naming a dropped sequence or type refuses it too. And a
//! routine or a trigger action that keeps a schema by name passes over a schema of that name that
//! another role made since: it does not read what that role put there.
//!
//! The fixture `dropped_schema_readers.wal` is the log of a data directory the release before this
//! one wrote, which let a table or schema be dropped under a policy of another table (it is
//! described in full in `schema_trust.rs`). Of it, this file reads:
//!
//! - the roles `bob` and `alice` (`CREATEDB`);
//! - `secrets (id, body)` holding two rows under the policy `gate`, `FOR SELECT USING ((SELECT
//!   bool_or(on_) FROM app.flags))`, and `notes (id)` holding two rows under `notes_gate`, the same
//!   over `gone`; both readable by `bob`, with row-level security on;
//! - `memos (id)` holding two rows under `kept`, the same over `switch`, which holds `true`; both
//!   readable by `bob`;
//! - then `DROP TABLE gone` and `DROP SCHEMA app CASCADE`, which left `gate` and `notes_gate`
//!   reading names whose objects were gone.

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
use wire_session::{Conn, Db, ok, one, open, refusal, refused, session};

/// `bob`, who reads `secrets` under a policy; `alice`, who may make schemas.
async fn readers(db: &mut Db) -> Conn {
    ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
    ok(&mut db.root, "ALTER ROLE alice CREATEDB").await;
    session(db, "bob").await
}

/// The table `secrets` with two rows under row-level security, readable by `bob`.
async fn secrets(db: &mut Db) {
    for sql in [
        "CREATE TABLE public.secrets (v INT)",
        "INSERT INTO public.secrets VALUES (1), (2)",
        "ALTER TABLE public.secrets ENABLE ROW LEVEL SECURITY",
        "GRANT SELECT ON public.secrets TO bob",
    ] {
        ok(&mut db.root, sql).await;
    }
}

/// `alice` makes the schema `schema` again, with a table `table (open boolean)` holding `true` that
/// `bob` may read.
async fn plant(alice: &mut Conn, schema: &str, table: &str) {
    for sql in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.{table} (open BOOLEAN)"),
        format!("INSERT INTO {schema}.{table} VALUES (true)"),
        format!("GRANT USAGE ON SCHEMA {schema} TO bob"),
        format!("GRANT SELECT ON {schema}.{table} TO bob"),
    ] {
        ok(alice, &sql).await;
    }
}

const COUNT: &str = "SELECT count(*) FROM secrets";

/// A policy reading `app.flags` by its qualified name. The table cannot
/// be dropped under it; dropping the schema with `CASCADE` drops the policy too, so the schema
/// `alice` makes again later is never read, and `bob` keeps seeing no row.
#[tokio::test]
async fn a_policy_does_not_follow_a_dropped_schema_to_a_new_one() {
    let mut db = Db::new().await;
    let mut bob = readers(&mut db).await;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.flags (open boolean)",
        "INSERT INTO app.flags VALUES (false)",
    ] {
        ok(&mut db.root, sql).await;
    }
    secrets(&mut db).await;
    for sql in [
        "CREATE POLICY p ON secrets FOR SELECT USING ((SELECT open FROM app.flags LIMIT 1))",
        "GRANT USAGE ON SCHEMA app TO bob",
        "GRANT SELECT ON app.flags TO bob",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut bob, COUNT).await, "0");

    let message = refusal(&mut db.root, "DROP TABLE app.flags", "2BP01").await;
    assert!(message.contains("policy p on table secrets"), "{message}");
    refused(&mut db.root, "DROP TABLE app.flags RESTRICT", "2BP01").await;
    refused(&mut db.root, "DROP SCHEMA app", "2BP01").await;
    ok(&mut db.root, "DROP SCHEMA app CASCADE").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM information_schema.nusadb_policies WHERE policy_name = 'p'"
        )
        .await,
        "0"
    );
    // Row-level security with no policy left shows nothing.
    assert_eq!(one(&mut bob, COUNT).await, "0");

    plant(&mut db.alice, "app", "flags").await;
    assert_eq!(one(&mut bob, COUNT).await, "0");
}

/// A policy calling a function whose body reads `flags` of `app`, bound when it was made under
/// `app, public` or named qualified: dropping the table or the schema is refused, `CASCADE` too,
/// naming the function, until the function no longer reads it.
#[tokio::test]
async fn a_function_a_policy_calls_holds_up_the_drop_of_what_it_reads() {
    let mut db = Db::new().await;
    let mut bob = readers(&mut db).await;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.flags (open BOOLEAN)",
        "INSERT INTO app.flags VALUES (false)",
        "SET search_path = app, public",
        "CREATE FUNCTION public.gate() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT (SELECT bool_or(open) FROM flags) $$",
        "RESET search_path",
        "CREATE FUNCTION gate_ns() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN RETURN (SELECT bool_or(open) FROM app.flags); END $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    secrets(&mut db).await;
    for sql in [
        "CREATE POLICY p ON secrets FOR SELECT USING (gate() OR gate_ns())",
        "GRANT USAGE ON SCHEMA app TO bob",
        "GRANT SELECT ON app.flags TO bob",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut bob, COUNT).await, "0");

    for sql in [
        "DROP TABLE app.flags",
        "DROP TABLE app.flags CASCADE",
        "DROP SCHEMA app CASCADE",
    ] {
        let message = refusal(&mut db.root, sql, "2BP01").await;
        assert!(
            message.contains("function gate()") || message.contains("function gate_ns()"),
            "{sql}: {message}"
        );
    }
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM app.flags").await,
        "1"
    );

    // Once neither body reads it, the schema goes.
    for sql in [
        "CREATE OR REPLACE FUNCTION gate() RETURNS BOOLEAN LANGUAGE sql AS $$ SELECT false $$",
        "CREATE OR REPLACE FUNCTION gate_ns() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN RETURN false; END $$",
        "DROP SCHEMA app CASCADE",
    ] {
        ok(&mut db.root, sql).await;
    }
    plant(&mut db.alice, "app", "flags").await;
    assert_eq!(one(&mut bob, COUNT).await, "0");
}

/// A function made under the default path keeps the schema named after its owner in its path. Once
/// that schema is dropped and `alice`, who may make schemas, makes one of the name, the function
/// passes over it: a function name its body did not bind when it was made (one made later) is not
/// answered by hers.
#[tokio::test]
async fn a_routine_passes_over_a_schema_another_role_made_under_a_kept_name() {
    let mut db = Db::new().await;
    let mut bob = readers(&mut db).await;
    for sql in [
        "CREATE SCHEMA \"nusadb-root\"",
        "CREATE TABLE public.gate_late (open BOOLEAN)",
        "INSERT INTO public.gate_late VALUES (false)",
        "GRANT SELECT ON public.gate_late TO bob",
        // Made before the function it calls exists, so the name is looked up in the kept path.
        "CREATE FUNCTION public.late() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN RETURN gate_late_open(); END $$",
        "CREATE FUNCTION public.gate_late_open() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT (SELECT bool_or(open) FROM gate_late) $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    secrets(&mut db).await;
    ok(
        &mut db.root,
        "CREATE POLICY p ON public.secrets FOR SELECT USING (late())",
    )
    .await;
    assert_eq!(one(&mut db.root, "SELECT late()").await, "false");
    assert_eq!(one(&mut bob, COUNT).await, "0");

    ok(&mut db.root, "DROP SCHEMA \"nusadb-root\"").await;
    plant(&mut db.alice, "\"nusadb-root\"", "gate_late").await;
    ok(
        &mut db.alice,
        "CREATE FUNCTION \"nusadb-root\".gate_late_open() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT true $$",
    )
    .await;
    assert_eq!(one(&mut bob, COUNT).await, "0");
    assert_eq!(one(&mut db.root, "SELECT late()").await, "false");

    // It calls the default schema's function, which goes on deciding.
    ok(&mut db.root, "UPDATE public.gate_late SET open = true").await;
    assert_eq!(one(&mut bob, COUNT).await, "2");
}

/// A routine keeps the owner of each schema it names: a schema another ordinary role owned when the
/// routine was made keeps answering, while a schema given to such a role since answers nothing, and
/// a call that needs it fails, naming the schema. Given to its owner again, the routine notes the
/// owners as they are then.
#[tokio::test]
async fn a_schema_given_to_another_role_answers_nothing_until_the_routine_is_bound_again() {
    let mut db = Db::new().await;
    readers(&mut db).await;
    plant(&mut db.alice, "tenant", "flags").await;
    for sql in [
        "CREATE SCHEMA ops",
        "CREATE TABLE ops.flags (open BOOLEAN)",
        "INSERT INTO ops.flags VALUES (false)",
        "CREATE FUNCTION public.ops_open() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT (SELECT bool_or(open) FROM ops.flags) $$",
        "CREATE FUNCTION public.tenant_open() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT (SELECT bool_or(open) FROM tenant.flags) $$",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.root, "SELECT ops_open()").await, "false");
    assert_eq!(one(&mut db.root, "SELECT tenant_open()").await, "true");
    ok(&mut db.root, "ALTER SCHEMA ops OWNER TO alice").await;
    let message = refusal(&mut db.root, "SELECT ops_open()", "42P01").await;
    assert!(message.contains("schema ops"), "{message}");
    assert_eq!(one(&mut db.root, "SELECT tenant_open()").await, "true");
    ok(
        &mut db.root,
        "ALTER FUNCTION ops_open() OWNER TO \"nusadb-root\"",
    )
    .await;
    assert_eq!(one(&mut db.root, "SELECT ops_open()").await, "false");
}

/// A trigger action writing `ops.audit`, by its qualified name or bound to `ops` when it was made:
/// the table cannot be dropped under it, `DROP SCHEMA ... CASCADE` drops the trigger, and an insert
/// after `alice` makes `ops.audit` again writes nothing into it.
#[tokio::test]
async fn a_trigger_does_not_write_into_a_schema_made_again() {
    let mut db = Db::new().await;
    let mut bob = readers(&mut db).await;
    for sql in [
        "CREATE SCHEMA ops",
        "CREATE TABLE ops.audit (id INT)",
        "CREATE TABLE orders (id INT)",
        "GRANT INSERT ON orders TO bob",
        "GRANT USAGE ON SCHEMA ops TO bob",
        "GRANT INSERT ON ops.audit TO bob",
        "CREATE TRIGGER t_qualified AFTER INSERT ON orders FOR EACH ROW \
         INSERT INTO ops.audit VALUES (NEW.id)",
        "SET search_path = ops, public",
        "CREATE TRIGGER t_bound AFTER INSERT ON public.orders FOR EACH ROW \
         INSERT INTO audit VALUES (NEW.id + 100)",
        "RESET search_path",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut bob, "INSERT INTO orders VALUES (1)").await;
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM ops.audit").await,
        "2"
    );

    let message = refusal(&mut db.root, "DROP TABLE ops.audit", "2BP01").await;
    assert!(message.contains("on table orders"), "{message}");
    ok(&mut db.root, "DROP SCHEMA ops CASCADE").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM information_schema.triggers WHERE event_object_table = 'orders'"
        )
        .await,
        "0"
    );

    for sql in [
        "CREATE SCHEMA ops",
        "CREATE TABLE ops.audit (id INT)",
        "GRANT USAGE ON SCHEMA ops TO bob",
        "GRANT INSERT ON ops.audit TO bob",
    ] {
        ok(&mut db.alice, sql).await;
    }
    ok(&mut bob, "INSERT INTO orders VALUES (2)").await;
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM ops.audit").await,
        "0"
    );
}

/// `RESTRICT` and `CASCADE` for a policy reading a view, a materialized view, a partition, and a
/// table through a view: refused without `CASCADE`, which drops the policy with what it reads.
#[tokio::test]
async fn a_policy_reading_a_relation_goes_with_it_under_cascade() {
    let mut db = Db::new().await;
    let mut bob = readers(&mut db).await;
    secrets(&mut db).await;
    for sql in [
        "CREATE TABLE flags (open BOOLEAN)",
        "INSERT INTO flags VALUES (true)",
        "CREATE VIEW open_flags AS SELECT open FROM flags",
        "CREATE MATERIALIZED VIEW flag_copy AS SELECT open FROM flags",
        "CREATE TABLE parts (id INT, open BOOLEAN) PARTITION BY RANGE (id)",
        "CREATE TABLE parts_1 PARTITION OF parts FOR VALUES FROM (0) TO (10)",
        "INSERT INTO parts VALUES (1, true)",
        "CREATE POLICY by_view ON secrets FOR SELECT \
         USING ((SELECT bool_and(open) FROM open_flags))",
        "CREATE POLICY by_matview ON secrets FOR SELECT \
         USING ((SELECT bool_and(open) FROM flag_copy))",
        "CREATE POLICY by_part ON secrets FOR SELECT \
         USING ((SELECT bool_and(open) FROM parts_1))",
    ] {
        ok(&mut db.root, sql).await;
    }
    let policies = "SELECT count(*) FROM information_schema.nusadb_policies";
    assert_eq!(one(&mut db.root, policies).await, "3");

    let message = refusal(&mut db.root, "DROP VIEW open_flags", "2BP01").await;
    assert!(message.contains("policy by_view"), "{message}");
    let message = refusal(&mut db.root, "DROP MATERIALIZED VIEW flag_copy", "2BP01").await;
    assert!(message.contains("policy by_matview"), "{message}");
    let message = refusal(&mut db.root, "DROP TABLE parts", "2BP01").await;
    assert!(message.contains("policy by_part"), "{message}");
    refused(&mut db.root, "DROP TABLE flags", "2BP01").await;

    ok(&mut db.root, "DROP TABLE parts CASCADE").await;
    assert_eq!(one(&mut db.root, policies).await, "2");
    ok(&mut db.root, "DROP MATERIALIZED VIEW flag_copy CASCADE").await;
    assert_eq!(one(&mut db.root, policies).await, "1");
    // The view goes with the table, and the policy reading the view with it.
    ok(&mut db.root, "DROP TABLE flags CASCADE").await;
    assert_eq!(one(&mut db.root, policies).await, "0");
    assert_eq!(one(&mut bob, COUNT).await, "0");
    ok(&mut db.root, "CREATE TABLE flags (open BOOLEAN)").await;
    ok(
        &mut db.root,
        "CREATE VIEW open_flags AS SELECT true AS open",
    )
    .await;
    assert_eq!(one(&mut bob, COUNT).await, "0");
}

/// A sequence, a type or a function that a view, a policy, a routine or a trigger names cannot be
/// dropped, `CASCADE` or not; dropped with its schema, what is in the schema goes with it.
#[tokio::test]
async fn a_named_sequence_type_or_function_is_held_by_its_readers() {
    let mut db = Db::new().await;
    readers(&mut db).await;
    secrets(&mut db).await;
    for sql in [
        "CREATE SEQUENCE ids",
        "CREATE FUNCTION next_id() RETURNS BIGINT LANGUAGE sql AS $$ SELECT nextval('ids') $$",
        "CREATE TYPE lvl AS ENUM ('low', 'high')",
        "CREATE POLICY ordered ON secrets FOR SELECT USING ('low'::lvl < 'high'::lvl)",
        "CREATE TYPE mood AS ENUM ('ok', 'bad')",
        "CREATE VIEW moods AS SELECT CAST('ok' AS mood) AS m",
        "CREATE SCHEMA app",
        "CREATE TYPE app.pace AS ENUM ('slow', 'fast')",
        "CREATE FUNCTION slow() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT 'slow'::app.pace < 'fast'::app.pace $$",
        "CREATE FUNCTION inner_f() RETURNS INT LANGUAGE sql AS $$ SELECT 1 $$",
        "CREATE FUNCTION outer_f() RETURNS INT LANGUAGE sql AS $$ SELECT inner_f() + 1 $$",
        "CREATE TABLE orders (id INT)",
        "CREATE FUNCTION stamp() RETURNS INT LANGUAGE sql AS $$ SELECT 7 $$",
        "CREATE TABLE stamps (v INT)",
        "CREATE TRIGGER t_stamp AFTER INSERT ON orders FOR EACH ROW \
         INSERT INTO stamps VALUES (stamp())",
    ] {
        ok(&mut db.root, sql).await;
    }
    for (sql, dependent) in [
        ("DROP SEQUENCE ids", "function next_id()"),
        ("DROP SEQUENCE ids CASCADE", "function next_id()"),
        ("DROP TYPE lvl", "policy ordered on table secrets"),
        ("DROP TYPE mood", "view moods"),
        ("DROP TYPE app.pace", "function slow()"),
        ("DROP SCHEMA app CASCADE", "function slow()"),
        ("DROP FUNCTION inner_f()", "function outer_f()"),
        ("DROP FUNCTION stamp()", "trigger t_stamp on table orders"),
    ] {
        let message = refusal(&mut db.root, sql, "2BP01").await;
        assert!(message.contains(dependent), "{sql}: {message}");
    }
    assert_eq!(one(&mut db.root, "SELECT outer_f()").await, "2");
    ok(&mut db.root, "INSERT INTO orders VALUES (1)").await;
    assert_eq!(one(&mut db.root, "SELECT v FROM stamps").await, "7");

    // A routine of the schema itself goes with it.
    for sql in [
        "CREATE SCHEMA s2",
        "CREATE TABLE s2.t (v INT)",
        "CREATE SEQUENCE s2.n",
        "CREATE FUNCTION s2.reads() RETURNS BIGINT LANGUAGE sql AS \
         $$ SELECT (SELECT count(*) FROM s2.t) + nextval('s2.n') $$",
        "DROP SCHEMA s2 CASCADE",
        // Functions dropped together do not hold each other up.
        "DROP FUNCTION outer_f, inner_f",
    ] {
        ok(&mut db.root, sql).await;
    }
}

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

/// A policy an earlier build left reading a dropped table or schema is found as the database opens
/// and reads as `false` from then on: an object made again under the name, by a role that may make
/// schemas or by a superuser, grants no row. A policy that reads what exists is left alone, and a
/// new text for a frozen policy lets it go.
#[tokio::test]
async fn a_policy_an_earlier_build_left_dangling_grants_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    assert_eq!(
        nusadb_sql::freeze_dangling_policies(&*engine).unwrap(),
        [
            "policy gate on table secrets",
            "policy notes_gate on table notes"
        ]
    );
    // Found once: a later open reports nothing new.
    assert!(
        nusadb_sql::freeze_dangling_policies(&*engine)
            .unwrap()
            .is_empty()
    );
    let mut root = open(&engine, "nusadb-root").await;
    let mut alice = open(&engine, "alice").await;
    let mut bob = open(&engine, "bob").await;
    assert_eq!(one(&mut bob, "SELECT count(*) FROM memos").await, "2");
    assert_eq!(one(&mut bob, "SELECT count(*) FROM secrets").await, "0");
    // `alice` makes `app.flags` again, holding `true`.
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.flags (on_ BOOLEAN)",
        "INSERT INTO app.flags VALUES (true)",
        "GRANT USAGE ON SCHEMA app TO bob",
        "GRANT SELECT ON app.flags TO bob",
    ] {
        ok(&mut alice, sql).await;
    }
    assert_eq!(one(&mut bob, "SELECT count(*) FROM secrets").await, "0");
    // So does a superuser make `gone` again.
    for sql in [
        "CREATE TABLE public.gone (on_ BOOLEAN)",
        "INSERT INTO public.gone VALUES (true)",
        "GRANT SELECT ON public.gone TO bob",
    ] {
        ok(&mut root, sql).await;
    }
    assert_eq!(one(&mut bob, "SELECT count(*) FROM notes").await, "0");
    // A change of roles alone keeps the texts, and the policy frozen; so does a rename.
    ok(&mut root, "ALTER POLICY notes_gate ON notes TO bob").await;
    ok(
        &mut root,
        "ALTER POLICY notes_gate ON notes RENAME TO gate2",
    )
    .await;
    assert_eq!(one(&mut bob, "SELECT count(*) FROM notes").await, "0");
    // A new text is read afresh.
    ok(
        &mut root,
        "ALTER POLICY gate2 ON notes USING ((SELECT bool_or(on_) FROM public.gone))",
    )
    .await;
    assert_eq!(one(&mut bob, "SELECT count(*) FROM notes").await, "2");
    // The frozen policy survives a restart, and dropping it lets the table be read by the rest.
    drop((root, alice, bob));
    // The sessions' tasks let go of the engine as they see their connections close.
    while Arc::strong_count(&engine) > 1 {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    drop(engine);
    let engine: Arc<dyn StorageEngine> =
        Arc::new(BtreeEngine::open(dir.path().join("btree.wal")).expect("reopen"));
    let mut root = open(&engine, "nusadb-root").await;
    let mut bob = open(&engine, "bob").await;
    assert_eq!(one(&mut bob, "SELECT count(*) FROM secrets").await, "0");
    ok(&mut root, "DROP POLICY gate ON secrets").await;
    ok(
        &mut root,
        "CREATE POLICY gate ON secrets FOR SELECT USING ((SELECT bool_or(on_) FROM app.flags))",
    )
    .await;
    assert_eq!(one(&mut bob, "SELECT count(*) FROM secrets").await, "2");
}
