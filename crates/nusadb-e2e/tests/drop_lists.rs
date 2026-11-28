//! A `DROP` that names one object twice in its list, by the same name or two that resolve to it,
//! drops it once: for tables, views, materialized views, indexes, sequences, schemas and roles. The
//! list still drops all or nothing.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, run_as};

/// How many relations named `name` `information_schema.tables` or `information_schema.views` lists.
async fn relations(conn: &mut Conn, name: &str) -> String {
    one(
        conn,
        &format!(
            "SELECT (SELECT count(*) FROM information_schema.tables WHERE table_name = '{name}') \
             + (SELECT count(*) FROM information_schema.views WHERE table_name = '{name}')"
        ),
    )
    .await
}

#[tokio::test]
async fn a_name_repeated_in_one_drop_drops_its_object_once() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        ok(root, "CREATE SCHEMA app").await;
        ok(root, "CREATE TABLE ti (a INT)").await;
        // (what to create, the DROP, a relation that must be gone after it, or "")
        for (create, drop, gone) in [
            ("CREATE TABLE t1 (a INT)", "DROP TABLE t1, t1", "t1"),
            (
                "CREATE TABLE t1 (a INT)",
                "DROP TABLE t1, public.t1, T1",
                "t1",
            ),
            ("CREATE TABLE \"Q\" (a INT)", "DROP TABLE \"Q\", \"Q\"", "Q"),
            (
                "CREATE TABLE t1 (a INT); CREATE TABLE t2 (a INT)",
                "DROP TABLE t1, t2, t1",
                "t2",
            ),
            (
                "CREATE TABLE t1 (a INT)",
                "DROP TABLE IF EXISTS t1, t1",
                "t1",
            ),
            (
                "CREATE TABLE app.t1 (a INT)",
                "DROP TABLE app.t1, app.t1",
                "t1",
            ),
            ("CREATE VIEW v1 AS SELECT 1 AS x", "DROP VIEW v1, v1", "v1"),
            (
                "CREATE VIEW v1 AS SELECT 1 AS x",
                "DROP VIEW v1, public.v1 CASCADE",
                "v1",
            ),
            (
                "CREATE MATERIALIZED VIEW mv1 AS SELECT 1 AS x",
                "DROP MATERIALIZED VIEW mv1, mv1",
                "mv1",
            ),
            (
                "CREATE MATERIALIZED VIEW mv1 AS SELECT 1 AS x",
                "DROP MATERIALIZED VIEW IF EXISTS mv1, public.mv1, mv1",
                "mv1",
            ),
            ("CREATE INDEX i1 ON ti (a)", "DROP INDEX i1, i1", ""),
            ("CREATE INDEX i1 ON ti (a)", "DROP INDEX i1, public.i1", ""),
            ("CREATE SEQUENCE s1", "DROP SEQUENCE s1, s1", "s1"),
            ("CREATE SEQUENCE s1", "DROP SEQUENCE s1, public.s1", "s1"),
            ("CREATE SCHEMA sc1", "DROP SCHEMA sc1, sc1", ""),
            ("CREATE SCHEMA sc1", "DROP SCHEMA IF EXISTS sc1, SC1", ""),
            ("CREATE ROLE r1", "DROP ROLE r1, r1", ""),
            ("CREATE ROLE r1", "DROP USER IF EXISTS r1, r1", ""),
        ] {
            for part in create.split("; ") {
                ok(root, part).await;
            }
            if let Err(code) = run_as(root, drop, extended).await {
                panic!("`{drop}` (extended: {extended}) was refused with {code}");
            }
            if !gone.is_empty() {
                assert_eq!(relations(root, gone).await, "0", "`{drop}`");
            }
            // Each object is gone, so the name is free to make again.
            for part in create.split("; ") {
                ok(root, part).await;
            }
            for cleanup in [
                "DROP INDEX IF EXISTS i1",
                "DROP TABLE IF EXISTS t1, t2, \"Q\"",
                "DROP TABLE IF EXISTS app.t1",
                "DROP VIEW IF EXISTS v1",
                "DROP MATERIALIZED VIEW IF EXISTS mv1",
                "DROP SEQUENCE IF EXISTS s1",
                "DROP SCHEMA IF EXISTS sc1",
                "DROP ROLE IF EXISTS r1",
            ] {
                ok(root, cleanup).await;
            }
        }
    }
}

/// A repeated name keeps the list one statement: a name that is not there still drops nothing.
#[tokio::test]
async fn a_list_with_a_repeated_name_still_drops_all_or_nothing() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t1 (a INT)").await;
    ok(root, "CREATE TABLE t2 (a INT)").await;
    assert_eq!(
        run_as(root, "DROP TABLE t1, t1, nosuch, t2", false)
            .await
            .unwrap_err(),
        "42P01"
    );
    assert_eq!(relations(root, "t1").await, "1");
    assert_eq!(relations(root, "t2").await, "1");
    ok(root, "CREATE ROLE r1").await;
    assert_eq!(
        run_as(root, "DROP ROLE r1, r1, nosuch_role", false)
            .await
            .unwrap_err(),
        "42704"
    );
    ok(root, "DROP ROLE r1").await;
}
