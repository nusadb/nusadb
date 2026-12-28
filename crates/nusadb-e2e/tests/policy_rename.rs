//! `ALTER POLICY p ON t RENAME TO q` gives a row-level security policy a new name. The policy keeps
//! its command, roles and predicates, the names its predicates were bound to when it was made and
//! the functions they call, and goes on filtering the same rows under the new name. Like the other
//! policy statements it is a superuser's statement.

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
use wire_session::{Conn, DENIED, Db, ok, one, refused};

/// The `schema.table.name` of every policy, in order.
async fn policies(conn: &mut Conn) -> String {
    one(
        conn,
        "SELECT coalesce(string_agg(table_schema || '.' || table_name || '.' || policy_name, ',' \
         ORDER BY table_schema, table_name, policy_name), '') \
         FROM information_schema.nusadb_policies",
    )
    .await
}

/// The ids of `table` the session reads, in order.
async fn ids(conn: &mut Conn, table: &str) -> String {
    one(
        conn,
        &format!("SELECT coalesce(string_agg(CAST(id AS TEXT), ',' ORDER BY id), '') FROM {table}"),
    )
    .await
}

/// Tables `a.t`, `b.t` and `public.t` with rows 1 (v = 1) and 2 (v = 20), row-level security on
/// each, readable by `alice`, and a policy `p` on each of `a.t` and `b.t`.
async fn guarded(db: &mut Db) {
    for sql in [
        "CREATE SCHEMA a",
        "CREATE SCHEMA b",
        "CREATE TABLE a.t (id INT PRIMARY KEY, v INT)",
        "CREATE TABLE b.t (id INT PRIMARY KEY, v INT)",
        "CREATE TABLE public.t (id INT PRIMARY KEY, v INT)",
        "INSERT INTO a.t VALUES (1, 1), (2, 20)",
        "INSERT INTO b.t VALUES (1, 1), (2, 20)",
        "INSERT INTO public.t VALUES (1, 1), (2, 20)",
        "ALTER TABLE a.t ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE b.t ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE public.t ENABLE ROW LEVEL SECURITY",
        "GRANT USAGE ON SCHEMA a TO alice",
        "GRANT USAGE ON SCHEMA b TO alice",
        "GRANT SELECT ON a.t, b.t, public.t TO alice",
        "CREATE POLICY p ON a.t FOR SELECT TO alice USING (v > 10)",
        "CREATE POLICY p ON b.t FOR SELECT USING (v < 10)",
        "CREATE POLICY q ON public.t FOR SELECT USING (v < 10)",
    ] {
        ok(&mut db.root, sql).await;
    }
}

#[tokio::test]
async fn a_renamed_policy_filters_as_before_under_its_new_name() {
    let mut db = Db::new().await;
    guarded(&mut db).await;
    ok(&mut db.root, "ALTER POLICY p ON a.t RENAME TO kept").await;
    assert_eq!(policies(&mut db.root).await, "a.t.kept,b.t.p,public.t.q");
    assert_eq!(ids(&mut db.alice, "a.t").await, "2");
    assert_eq!(ids(&mut db.alice, "b.t").await, "1");
    assert_eq!(
        one(
            &mut db.root,
            "SELECT command || ' ' || array_to_string(roles, ',') || ' ' || using_clause \
             FROM information_schema.nusadb_policies WHERE policy_name = 'kept'",
        )
        .await,
        "SELECT alice v > 10"
    );
    // The old name is gone; the new one is what DROP and ALTER POLICY name.
    refused(&mut db.root, "DROP POLICY p ON a.t", "42704").await;
    refused(&mut db.root, "ALTER POLICY p ON a.t USING (true)", "42704").await;
    ok(&mut db.root, "ALTER POLICY kept ON a.t USING (v > 100)").await;
    assert_eq!(ids(&mut db.alice, "a.t").await, "");
    ok(&mut db.root, "DROP POLICY kept ON a.t").await;
    assert_eq!(policies(&mut db.root).await, "b.t.p,public.t.q");

    // A bare table name resolves through the search path; a quoted new name keeps its case.
    ok(&mut db.root, "SET search_path = b, public").await;
    ok(&mut db.root, "ALTER POLICY p ON t RENAME TO \"Mixed\"").await;
    ok(&mut db.root, "RESET search_path").await;
    ok(&mut db.root, "ALTER POLICY q ON t RENAME TO r").await;
    assert_eq!(policies(&mut db.root).await, "b.t.Mixed,public.t.r");
    assert_eq!(ids(&mut db.alice, "b.t").await, "1");
    assert_eq!(ids(&mut db.alice, "public.t").await, "1");
}

#[tokio::test]
async fn a_rename_is_refused_for_a_taken_name_a_missing_policy_or_table_and_a_non_superuser() {
    let mut db = Db::new().await;
    guarded(&mut db).await;
    ok(&mut db.root, "CREATE POLICY other ON a.t USING (true)").await;
    // The new name is checked first, and a policy's own name is taken too.
    refused(
        &mut db.root,
        "ALTER POLICY p ON a.t RENAME TO other",
        "42710",
    )
    .await;
    refused(&mut db.root, "ALTER POLICY p ON a.t RENAME TO p", "42710").await;
    refused(
        &mut db.root,
        "ALTER POLICY nosuch ON a.t RENAME TO other",
        "42710",
    )
    .await;
    refused(
        &mut db.root,
        "ALTER POLICY nosuch ON a.t RENAME TO x",
        "42704",
    )
    .await;
    // A policy of the name on a namesake table elsewhere is another policy.
    refused(
        &mut db.root,
        "ALTER POLICY other ON b.t RENAME TO x",
        "42704",
    )
    .await;
    refused(&mut db.root, "ALTER POLICY q ON a.t RENAME TO x", "42704").await;
    ok(&mut db.root, "ALTER POLICY p ON b.t RENAME TO other").await;
    for sql in [
        "ALTER POLICY p ON nosuch RENAME TO x",
        "ALTER POLICY p ON nosuch.t RENAME TO x",
    ] {
        refused(&mut db.root, sql, "42P01").await;
    }
    // Like the other policy statements, a rename is the table owner's or a superuser's.
    ok(&mut db.root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(&mut db.owner, "CREATE TABLE mine (id INT)").await;
    ok(&mut db.root, "CREATE POLICY m ON mine USING (true)").await;
    ok(&mut db.owner, "ALTER POLICY m ON mine RENAME TO n").await;
    refused(&mut db.alice, "ALTER POLICY n ON mine RENAME TO x", DENIED).await;
    refused(&mut db.alice, "ALTER POLICY p ON a.t RENAME TO x", DENIED).await;
    refused(
        &mut db.alice,
        "ALTER POLICY p ON nosuch RENAME TO x",
        "42P01",
    )
    .await;
    assert_eq!(
        policies(&mut db.root).await,
        "a.t.other,a.t.p,b.t.other,public.mine.n,public.t.q"
    );
    // A read-only transaction refuses it.
    ok(&mut db.root, "BEGIN READ ONLY").await;
    refused(&mut db.root, "ALTER POLICY p ON a.t RENAME TO x", "25006").await;
    ok(&mut db.root, "ROLLBACK").await;
}

#[tokio::test]
async fn a_rename_rolls_back_with_its_transaction_or_savepoint() {
    let mut db = Db::new().await;
    guarded(&mut db).await;
    ok(&mut db.root, "BEGIN").await;
    ok(&mut db.root, "ALTER POLICY p ON a.t RENAME TO p1").await;
    ok(&mut db.root, "SAVEPOINT s").await;
    ok(&mut db.root, "ALTER POLICY p1 ON a.t RENAME TO p2").await;
    assert_eq!(policies(&mut db.root).await, "a.t.p2,b.t.p,public.t.q");
    ok(&mut db.root, "ROLLBACK TO SAVEPOINT s").await;
    assert_eq!(policies(&mut db.root).await, "a.t.p1,b.t.p,public.t.q");
    // Another session sees nothing of it before the commit.
    let mut other = wire_session::session(&db, wire_session::ROOT).await;
    assert_eq!(policies(&mut other).await, "a.t.p,b.t.p,public.t.q");
    ok(&mut db.root, "ROLLBACK").await;
    assert_eq!(policies(&mut db.root).await, "a.t.p,b.t.p,public.t.q");
    assert_eq!(ids(&mut db.alice, "a.t").await, "2");
    ok(&mut db.root, "BEGIN").await;
    ok(&mut db.root, "ALTER POLICY p ON a.t RENAME TO p1").await;
    ok(&mut db.root, "COMMIT").await;
    assert_eq!(policies(&mut db.root).await, "a.t.p1,b.t.p,public.t.q");
    assert_eq!(ids(&mut db.alice, "a.t").await, "2");
}

/// The names a policy's predicate read were bound when it was made, and the functions it calls
/// were recorded: both stay with it under its new name.
#[tokio::test]
async fn a_renamed_policy_keeps_its_bindings_and_the_functions_it_calls() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA mine",
        "CREATE TABLE acl (who TEXT)",
        "INSERT INTO acl VALUES ('owner')",
        "CREATE TABLE mine.acl (who TEXT)",
        "INSERT INTO mine.acl VALUES ('alice')",
        "CREATE TABLE guarded (id INT, secret TEXT)",
        "INSERT INTO guarded VALUES (1, 's1')",
        "GRANT SELECT ON guarded, acl TO alice",
        "GRANT USAGE ON SCHEMA mine TO alice",
        "GRANT SELECT ON mine.acl TO alice",
        "ALTER TABLE guarded ENABLE ROW LEVEL SECURITY",
        "SET search_path = mine, public",
        "CREATE POLICY g ON guarded FOR SELECT USING (current_user IN (SELECT who FROM acl))",
        "RESET search_path",
        "CREATE FUNCTION positive(x INT) RETURNS BOOLEAN LANGUAGE SQL AS $$ SELECT x > 0 $$",
        "CREATE POLICY f ON guarded AS RESTRICTIVE FOR SELECT USING (positive(id))",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(ids(&mut db.alice, "guarded").await, "1");
    ok(&mut db.root, "ALTER POLICY g ON guarded RENAME TO g2").await;
    ok(&mut db.root, "ALTER POLICY f ON guarded RENAME TO f2").await;
    // `acl` still means `mine.acl`, whatever the path of the session renaming or reading.
    assert_eq!(ids(&mut db.alice, "guarded").await, "1");
    refused(&mut db.root, "DROP FUNCTION positive(INT)", "2BP01").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_dependencies WHERE kind = 'policy' AND name = 'f2'",
        )
        .await,
        "1"
    );
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_policy_bindings WHERE name LIKE '%\tg'",
        )
        .await,
        "0"
    );
    // A table rename takes the renamed policies along, bindings included.
    ok(&mut db.root, "ALTER TABLE guarded RENAME TO guarded2").await;
    assert_eq!(ids(&mut db.alice, "guarded2").await, "1");
    ok(&mut db.root, "DROP POLICY f2 ON guarded2").await;
    ok(&mut db.root, "DROP FUNCTION positive(INT)").await;
    assert_eq!(policies(&mut db.root).await, "public.guarded2.g2");
}

/// A policy row an earlier release wrote, which names no schema, is renamed as the default
/// schema's, and a renamed policy is what a reopened database has.
#[tokio::test]
async fn legacy_and_reopened_policies_are_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&path).unwrap());
        let mut root = wire_session::open(&engine, wire_session::ROOT).await;
        for sql in [
            "CREATE ROLE alice LOGIN",
            "CREATE TABLE nusadb_policies (\"table\" TEXT NOT NULL, name TEXT NOT NULL, \
             command TEXT NOT NULL, roles TEXT NOT NULL, \"using\" TEXT NOT NULL, \
             \"check\" TEXT NOT NULL, permissive TEXT NOT NULL)",
            "INSERT INTO nusadb_policies VALUES ('t', 'old', 'SELECT', '', 'v > 10', '', 't')",
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t VALUES (1, 1), (2, 20)",
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "GRANT SELECT ON t TO alice",
        ] {
            ok(&mut root, sql).await;
        }
        ok(&mut root, "ALTER POLICY old ON t RENAME TO new").await;
        assert_eq!(policies(&mut root).await, "public.t.new");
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
    assert_eq!(policies(&mut root).await, "public.t.new");
    assert_eq!(ids(&mut alice, "t").await, "2");
    refused(&mut root, "ALTER POLICY old ON t RENAME TO x", "42704").await;
    ok(&mut root, "ALTER POLICY new ON t RENAME TO newer").await;
    assert_eq!(ids(&mut alice, "t").await, "2");
    ok(&mut root, "DROP POLICY newer ON t").await;
    assert_eq!(policies(&mut root).await, "");
}
