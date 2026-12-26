//! Types, domains and materialized views an earlier release made, read by this release.
//!
//! The fixture `types_from_an_earlier_release.wal` is the log of a data directory an earlier
//! release wrote, when types, domains and materialized views lived in the default schema only:
//!
//! - the role `alice`, the schema `app` and its table `t (id INT PRIMARY KEY, v INT)` holding
//!   `(1, 10)` and `(2, 20)`;
//! - the enum type `mood ('sad', 'ok')` (owned by `alice`, commented `feeling`), the composite
//!   type `pair (a INT, b INT)` and the domain `pos` over `INT` with `CHECK (VALUE > 0)` (commented
//!   `positive`), and the table `p (id INT PRIMARY KEY, m mood, c pair, d pos)` holding
//!   `(1, 'ok', ROW(1, 2), 5)`;
//! - the enum type `"app.e" ('planted')` of the default schema, whose name holds a dot, and the
//!   table `dotted (e "app.e")` holding `'planted'`;
//! - the domain `"app.d"` over `INT` with `CHECK (VALUE > 0)` and the composite type `"app.c" (a
//!   INT, b INT)`, both of the default schema with names that hold a dot, and the table `dotted2 (d
//!   "app.d", c "app.c")` holding `(4, ROW(5, 6))`;
//! - the materialized view `mv` (`SELECT count(*) AS n FROM p`, commented `counts`, with `SELECT`
//!   granted to `alice`), the incrementally maintained `imv` (`SELECT id, v FROM app.t WHERE v >
//!   5`) and `"x.m"` (`SELECT 1 AS a`), whose name holds a dot.
//!
//! This release keeps every one of them where it was and under the name it had, and lets new
//! types, domains and materialized views be made in other schemas beside them.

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
use wire_session::{Conn, ROOT, ok, open, refused, run};

/// A copy of the fixture's log in `dir`, opened as a server opens a database.
fn legacy_engine(dir: &Path) -> Arc<dyn StorageEngine> {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/types_from_an_earlier_release.wal"),
        &wal,
    )
    .expect("copy the fixture");
    let engine = BtreeEngine::open(&wal).expect("open the engine");
    nusadb_sql::settle_incremental_views(&engine).expect("settle the incremental views");
    nusadb_sql::settle_materialized_views(&engine).expect("settle the materialized views");
    let engine: Arc<dyn StorageEngine> = Arc::new(engine);
    nusadb_sql::note_ambiguous_keys(&engine).expect("read the ambiguous keys");
    engine
}

/// The rows of `sql`, each as its values joined by `|`.
async fn lines(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|v| v.unwrap_or_else(|| "NULL".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[tokio::test]
async fn the_default_schemas_types_and_views_keep_working() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    let root = &mut root;
    assert_eq!(lines(root, "SELECT m, c, d FROM p").await, ["ok|(1,2)|5"]);
    refused(root, "INSERT INTO p VALUES (2, 'glad', NULL, 1)", "22P02").await;
    refused(root, "INSERT INTO p VALUES (2, 'sad', NULL, 0)", "23514").await;
    ok(root, "INSERT INTO p VALUES (2, 'sad', ROW(3, 4)::pair, 7)").await;
    assert_eq!(
        lines(root, "SELECT 'sad'::mood, 'ok'::public.mood").await,
        ["sad|ok"]
    );
    assert_eq!(lines(root, "SELECT n FROM mv").await, ["1"]);
    ok(root, "REFRESH MATERIALIZED VIEW mv").await;
    assert_eq!(lines(root, "SELECT n FROM public.mv").await, ["2"]);
    ok(root, "INSERT INTO app.t VALUES (3, 30)").await;
    assert_eq!(lines(root, "SELECT count(*) FROM imv").await, ["3"]);
    assert_eq!(lines(root, "SELECT a FROM \"x.m\"").await, ["1"]);
    ok(root, "REFRESH MATERIALIZED VIEW \"x.m\"").await;
    // The listings show them in the default schema, under their own names.
    assert_eq!(
        lines(
            root,
            "SELECT table_schema, table_name FROM information_schema.tables \
             WHERE table_type = 'MATERIALIZED VIEW' ORDER BY table_name",
        )
        .await,
        ["public|imv", "public|mv", "public|x.m"]
    );
    assert_eq!(
        lines(
            root,
            "SELECT user_defined_type_schema, user_defined_type_name \
             FROM information_schema.user_defined_types ORDER BY user_defined_type_name",
        )
        .await,
        ["public|app.c", "public|pair"]
    );
    assert_eq!(
        lines(
            root,
            "SELECT object_type, object_schema, object_name, description \
             FROM information_schema.nusadb_comments ORDER BY object_name",
        )
        .await,
        [
            "TYPE|public|mood|feeling",
            "MATERIALIZED VIEW|public|mv|counts",
            "DOMAIN|public|pos|positive",
        ]
    );
    assert_eq!(
        lines(
            root,
            "SELECT schema, name FROM nusadb_matviews ORDER BY name",
        )
        .await,
        ["public|imv", "public|mv", "public|x.m"]
    );
    // Owners and grants stay with them.
    let mut alice = open(&engine, "alice").await;
    assert_eq!(lines(&mut alice, "SELECT n FROM mv").await, ["2"]);
    ok(&mut alice, "COMMENT ON TYPE mood IS 'still mine'").await;
    refused(&mut alice, "DROP DOMAIN pos", "42501").await;
}

#[tokio::test]
async fn a_type_whose_name_holds_a_dot_is_never_another_schemas() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    let root = &mut root;
    assert_eq!(lines(root, "SELECT e FROM dotted").await, ["planted"]);
    assert_eq!(
        lines(root, "SELECT 'planted'::\"app.e\"").await,
        ["planted"]
    );
    // Schema `app` holds no type `e`, through a qualifier or the search path.
    refused(root, "SELECT 'planted'::app.e", "42704").await;
    ok(root, "SET search_path = app, public").await;
    refused(root, "SELECT 'planted'::e", "42704").await;
    assert_eq!(
        lines(root, "SELECT 'planted'::\"app.e\"").await,
        ["planted"]
    );
    ok(root, "RESET search_path").await;
    // While it exists, schema `app` cannot get a type of that key.
    refused(root, "CREATE TYPE app.e AS ENUM ('z')", "42710").await;
    refused(root, "DROP TYPE app.e", "42704").await;
    // Dropping the schema leaves it alone.
    ok(root, "DROP SCHEMA app CASCADE").await;
    assert_eq!(lines(root, "SELECT e FROM dotted").await, ["planted"]);
    refused(root, "SELECT * FROM imv", "42P01").await;
    // It goes once its column does, and then the name is free.
    ok(root, "DROP TABLE dotted").await;
    ok(root, "DROP TYPE \"app.e\"").await;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE TYPE app.e AS ENUM ('z')").await;
    assert_eq!(lines(root, "SELECT 'z'::app.e").await, ["z"]);
}

#[tokio::test]
async fn new_types_and_views_of_another_schema_stand_beside_them() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    let root = &mut root;
    for sql in [
        "CREATE TYPE app.mood AS ENUM ('calm')",
        "CREATE DOMAIN app.pos AS TEXT",
        "CREATE MATERIALIZED VIEW app.mv AS SELECT sum(v) AS n FROM app.t",
        "CREATE TABLE app.u (m app.mood, d app.pos)",
        "INSERT INTO app.u VALUES ('calm', 'text')",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(lines(root, "SELECT n FROM mv").await, ["1"]);
    assert_eq!(lines(root, "SELECT n FROM app.mv").await, ["30"]);
    refused(root, "SELECT 'calm'::mood", "22P02").await;
    ok(root, "SET search_path = app, public").await;
    assert_eq!(lines(root, "SELECT 'calm'::mood").await, ["calm"]);
    assert_eq!(lines(root, "SELECT n FROM mv").await, ["30"]);
    ok(root, "RESET search_path").await;
    assert!(run(root, "DROP TYPE app.mood").await.is_err());
    ok(root, "DROP TABLE app.u").await;
    ok(root, "DROP TYPE app.mood").await;
    assert_eq!(lines(root, "SELECT 'ok'::mood").await, ["ok"]);
}

#[tokio::test]
async fn a_domain_and_a_composite_whose_names_hold_a_dot_stay_the_default_schemas() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    let root = &mut root;
    assert_eq!(lines(root, "SELECT d, c FROM dotted2").await, ["4|(5,6)"]);
    refused(root, "INSERT INTO dotted2 VALUES (0, NULL)", "23514").await;
    ok(root, "INSERT INTO dotted2 VALUES (7, ROW(8, 9)::\"app.c\")").await;
    assert_eq!(lines(root, "SELECT (ROW(1, 2)::\"app.c\").b").await, ["2"]);
    // Schema `app` holds neither.
    refused(root, "CREATE TABLE nd (d app.d)", "42704").await;
    refused(root, "SELECT ROW(1, 2)::app.c", "42704").await;
    refused(root, "CREATE DOMAIN app.d AS INT", "42710").await;
    refused(root, "CREATE TYPE app.c AS (z INT)", "42710").await;
    assert_eq!(
        lines(
            root,
            "SELECT udt_schema, udt_name, attribute_name FROM information_schema.attributes \
             WHERE udt_name = 'app.c' ORDER BY ordinal_position",
        )
        .await,
        ["public|app.c|a", "public|app.c|b"]
    );
    // DROP SCHEMA leaves them, and the composite is still held by its column.
    ok(root, "DROP SCHEMA app CASCADE").await;
    assert_eq!(lines(root, "SELECT count(*) FROM dotted2").await, ["2"]);
    refused(root, "DROP TYPE \"app.c\"", "2BP01").await;
    ok(root, "DROP TABLE dotted2").await;
    ok(root, "DROP TYPE \"app.c\"").await;
    ok(root, "DROP DOMAIN \"app.d\"").await;
}
