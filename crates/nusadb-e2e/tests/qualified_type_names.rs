//! Types, domains and materialized views live in schemas as tables do. A statement names one bare,
//! resolved through the `search_path`, or as `schema.name`; the same name may stand for different
//! objects in two schemas, and the default schema's objects keep their bare names.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "integration test harness asserts via unwrap/panic/indexing over linear protocol scripts"
)]

mod wire_session;

use std::path::Path;
use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use wire_session::{Conn, Db, ROOT, ok, one, open, refused};

#[tokio::test]
async fn a_public_qualifier_names_the_default_schemas_type_and_domain() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TYPE public.mood AS ENUM ('x', 'y')",
        "CREATE TYPE public.pair AS (a INT, b INT)",
        "CREATE TYPE outer_pair AS (p public.pair)",
        "CREATE DOMAIN public.pos AS INT CHECK (VALUE > 0)",
        "CREATE TABLE tt (m public.mood, d public.pos)",
        "ALTER TABLE tt ADD COLUMN m2 public.mood",
        "INSERT INTO tt VALUES ('y', 1, 'x')",
        "COMMENT ON TYPE public.mood IS 'feeling'",
        "COMMENT ON DOMAIN public.pos IS 'positive'",
        "ALTER TYPE public.mood OWNER TO alice",
        "ALTER DOMAIN public.pos OWNER TO alice",
    ] {
        ok(root, sql).await;
    }
    refused(root, "INSERT INTO tt VALUES ('z', 1, 'x')", "22P02").await;
    refused(root, "INSERT INTO tt VALUES ('x', 0, 'x')", "23514").await;
    assert_eq!(one(root, "SELECT 'x'::public.mood").await, "x");
    assert_eq!(one(root, "SELECT CAST('y' AS public.mood)").await, "y");
    assert_eq!(one(root, "SELECT ROW(1, 2)::public.pair").await, "(1,2)");
    // The public spelling and the bare one name one type.
    refused(root, "CREATE TYPE mood AS ENUM ('z')", "42710").await;
    assert_eq!(
        one(
            root,
            "SELECT string_agg(description, ',' ORDER BY description) \
             FROM information_schema.nusadb_comments WHERE object_type IN ('TYPE', 'DOMAIN')",
        )
        .await,
        "feeling,positive"
    );
    refused(&mut db.owner, "DROP TYPE public.mood", "42501").await;
    let root = &mut db.root;
    ok(root, "DROP TABLE tt").await;
    ok(root, "DROP TYPE outer_pair").await;
    for sql in [
        "DROP TYPE public.mood",
        "DROP TYPE public.pair",
        "DROP DOMAIN public.pos",
        "DROP TYPE IF EXISTS public.mood",
        "DROP DOMAIN IF EXISTS public.pos",
    ] {
        ok(root, sql).await;
    }
    refused(root, "SELECT 'x'::mood", "42704").await;
}

#[tokio::test]
async fn types_and_domains_live_in_any_schema() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TYPE app.mood AS ENUM ('calm', 'busy')",
        "CREATE TYPE mood AS ENUM ('x', 'y')",
        "CREATE TYPE app.pair AS (a INT, b INT)",
        "CREATE TYPE outer_pair AS (p app.pair)",
        "CREATE DOMAIN app.pos AS INT CHECK (VALUE > 0)",
        "CREATE TABLE tt (m app.mood, d app.pos, p app.pair, n mood)",
        "CREATE TABLE app.t2 (m app.mood)",
        "ALTER TABLE tt ADD COLUMN m2 app.mood",
        "INSERT INTO tt VALUES ('busy', 1, ROW(1, 2), 'y', 'calm')",
        "INSERT INTO app.t2 VALUES ('calm')",
    ] {
        ok(root, sql).await;
    }
    // Each column keeps the type of its own schema.
    refused(
        root,
        "INSERT INTO tt VALUES ('x', 1, NULL, 'y', 'calm')",
        "22P02",
    )
    .await;
    refused(
        root,
        "INSERT INTO tt VALUES ('calm', 1, NULL, 'calm', 'calm')",
        "22P02",
    )
    .await;
    refused(
        root,
        "INSERT INTO tt VALUES ('calm', 0, NULL, 'x', 'calm')",
        "23514",
    )
    .await;
    assert_eq!(one(root, "SELECT m FROM tt").await, "busy");
    assert_eq!(one(root, "SELECT n FROM tt").await, "y");
    assert_eq!(one(root, "SELECT (p).b FROM tt").await, "2");
    assert_eq!(one(root, "SELECT 'busy'::app.mood").await, "busy");
    assert_eq!(one(root, "SELECT CAST('calm' AS app.mood)").await, "calm");
    assert_eq!(one(root, "SELECT ROW(3, 4)::app.pair").await, "(3,4)");
    refused(root, "SELECT 'x'::app.mood", "22P02").await;
    // A bare name resolves through the search path, the first schema holding the type winning.
    refused(root, "SELECT 'busy'::mood", "22P02").await;
    ok(root, "SET search_path = app, public").await;
    assert_eq!(one(root, "SELECT 'busy'::mood").await, "busy");
    assert_eq!(one(root, "SELECT ROW(5, 6)::pair").await, "(5,6)");
    ok(root, "CREATE TABLE app.t3 (m mood, d pos)").await;
    refused(root, "INSERT INTO app.t3 VALUES ('x', 1)", "22P02").await;
    ok(root, "INSERT INTO app.t3 VALUES ('busy', 1)").await;
    // An unqualified CREATE makes the type in the current schema.
    ok(root, "CREATE TYPE level AS ENUM ('lo', 'hi')").await;
    ok(root, "SET search_path = public").await;
    refused(root, "SELECT 'lo'::level", "42704").await;
    assert_eq!(one(root, "SELECT 'hi'::app.level").await, "hi");
    // A type takes a name of its own schema only: a relation or another type there holds it.
    refused(root, "CREATE TYPE app.mood AS ENUM ('z')", "42710").await;
    refused(root, "CREATE TYPE app.t2 AS ENUM ('z')", "42710").await;
    refused(root, "CREATE TABLE app.pair (id INT)", "42P07").await;
    refused(root, "CREATE TABLE app.mood (id INT)", "42710").await;
    ok(root, "CREATE TABLE pair (id INT)").await;
    ok(root, "DROP TABLE pair").await;
    refused(root, "CREATE TYPE nowhere.e AS ENUM ('z')", "3F000").await;
    // A name of a type holding a dot would be taken for a schema's.
    refused(root, "CREATE TYPE \"a.b\" AS ENUM ('z')", "42602").await;
    refused(root, "CREATE DOMAIN \"a.b\" AS INT", "42602").await;
    // The listings name each type by its schema.
    assert_eq!(
        one(
            root,
            "SELECT string_agg(user_defined_type_schema || '.' || user_defined_type_name, ',' \
             ORDER BY user_defined_type_schema || '.' || user_defined_type_name) FROM information_schema.user_defined_types",
        )
        .await,
        "app.pair,public.outer_pair"
    );
    assert_eq!(
        one(
            root,
            "SELECT string_agg(udt_schema || '.' || udt_name, ',' ORDER BY column_name) \
             FROM information_schema.columns WHERE table_name = 'tt' AND data_type = 'USER-DEFINED'",
        )
        .await,
        "app.mood,app.mood,public.mood"
    );
    assert_eq!(
        one(
            root,
            "SELECT attribute_udt_schema || '|' || attribute_udt_name \
             FROM information_schema.attributes \
             WHERE udt_schema = 'public' AND udt_name = 'outer_pair'",
        )
        .await,
        "app|pair"
    );
    // Comments, owners and privileges go with the schema's type.
    ok(root, "COMMENT ON TYPE app.mood IS 'feeling'").await;
    ok(root, "COMMENT ON DOMAIN app.pos IS 'positive'").await;
    refused(root, "COMMENT ON DOMAIN app.mood IS 'x'", "42809").await;
    assert_eq!(
        one(
            root,
            "SELECT string_agg(object_schema || '.' || object_name || '=' || description, ',' \
             ORDER BY object_schema || '.' || object_name || '=' || description) FROM information_schema.nusadb_comments \
             WHERE object_type IN ('TYPE', 'DOMAIN')",
        )
        .await,
        "app.mood=feeling,app.pos=positive"
    );
    ok(root, "ALTER TYPE app.mood OWNER TO alice").await;
    refused(root, "ALTER TYPE app.nothing OWNER TO alice", "42704").await;
    refused(&mut db.owner, "DROP TYPE app.mood", "42501").await;
    refused(&mut db.owner, "CREATE TYPE app.e AS ENUM ('z')", "42501").await;
    let root = &mut db.root;
    ok(root, "GRANT CREATE ON SCHEMA app TO owner").await;
    ok(&mut db.owner, "CREATE TYPE app.e AS ENUM ('z')").await;
    let root = &mut db.root;
    // A type in use is not dropped, and the public one of the name stays.
    refused(root, "DROP TYPE app.mood", "2BP01").await;
    refused(root, "DROP TYPE app.pair", "2BP01").await;
    refused(root, "DROP DOMAIN app.mood", "42809").await;
    refused(root, "DROP TYPE app.nothing", "42704").await;
    ok(root, "DROP TYPE IF EXISTS app.nothing").await;
    ok(root, "DROP DOMAIN IF EXISTS app.nothing").await;
    ok(root, "DROP TABLE tt").await;
    ok(root, "DROP TYPE outer_pair").await;
    ok(root, "DROP TABLE app.t2").await;
    ok(root, "DROP TABLE app.t3").await;
    ok(root, "DROP TYPE app.mood").await;
    ok(root, "DROP DOMAIN app.pos").await;
    assert_eq!(one(root, "SELECT 'y'::mood").await, "y");
    refused(root, "SELECT 'calm'::app.mood", "42704").await;
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM information_schema.nusadb_comments \
             WHERE object_type IN ('TYPE', 'DOMAIN')",
        )
        .await,
        "0"
    );
}

#[tokio::test]
async fn drop_schema_takes_its_types_domains_and_materialized_views() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TYPE app.mood AS ENUM ('calm')",
        "CREATE TYPE app.inner_pair AS (a INT)",
        "CREATE TYPE app.outer_pair AS (p app.inner_pair)",
        "CREATE DOMAIN app.pos AS INT CHECK (VALUE > 0)",
        "CREATE TABLE app.t (id INT, m app.mood)",
        "INSERT INTO app.t VALUES (1, 'calm')",
        "CREATE MATERIALIZED VIEW app.mv AS SELECT count(*) AS n FROM app.t",
        "CREATE TYPE mood AS ENUM ('calm')",
    ] {
        ok(root, sql).await;
    }
    refused(root, "DROP SCHEMA app", "2BP01").await;
    refused(root, "DROP SCHEMA app RESTRICT", "2BP01").await;
    // A table of another schema using one of its types holds it up.
    ok(root, "CREATE TABLE keep (m app.mood)").await;
    refused(root, "DROP SCHEMA app CASCADE", "2BP01").await;
    assert_eq!(one(root, "SELECT n FROM app.mv").await, "1");
    ok(root, "DROP TABLE keep").await;
    ok(root, "DROP SCHEMA app CASCADE").await;
    refused(root, "SELECT 'calm'::app.mood", "42704").await;
    assert_eq!(one(root, "SELECT 'calm'::mood").await, "calm");
    ok(root, "CREATE SCHEMA app").await;
    for sql in [
        "CREATE TYPE app.mood AS ENUM ('again')",
        "CREATE TYPE app.outer_pair AS (a INT)",
        "CREATE DOMAIN app.pos AS TEXT",
        "CREATE MATERIALIZED VIEW app.mv AS SELECT 2 AS n",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT n FROM app.mv").await, "2");
    // A schema holding only types is not empty either.
    ok(root, "CREATE SCHEMA only_types").await;
    ok(root, "CREATE DOMAIN only_types.d AS INT").await;
    refused(root, "DROP SCHEMA only_types", "2BP01").await;
    ok(root, "DROP SCHEMA only_types CASCADE").await;
}

#[tokio::test]
async fn materialized_views_live_in_any_schema() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (id INT PRIMARY KEY, v INT)",
        "INSERT INTO app.t VALUES (1, 10), (2, 20)",
        "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
        "INSERT INTO t VALUES (1, 1)",
        "CREATE MATERIALIZED VIEW app.mv AS SELECT sum(v) AS s FROM app.t",
        "CREATE MATERIALIZED VIEW mv AS SELECT sum(v) AS s FROM t",
        "CREATE MATERIALIZED VIEW app.inc WITH (incremental = true) AS \
         SELECT id, v FROM app.t WHERE v > 5",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT s FROM app.mv").await, "30");
    assert_eq!(one(root, "SELECT s FROM mv").await, "1");
    assert_eq!(one(root, "SELECT s FROM public.mv").await, "1");
    // Each name resolves through the search path, as a table's does.
    ok(root, "SET search_path = app, public").await;
    assert_eq!(one(root, "SELECT s FROM mv").await, "30");
    ok(root, "INSERT INTO app.t VALUES (3, 30)").await;
    ok(root, "REFRESH MATERIALIZED VIEW mv").await;
    assert_eq!(one(root, "SELECT s FROM mv").await, "60");
    assert_eq!(one(root, "SELECT s FROM public.mv").await, "1");
    // An unqualified CREATE makes it in the current schema.
    ok(root, "CREATE MATERIALIZED VIEW here AS SELECT 1 AS x").await;
    ok(root, "SET search_path = public").await;
    assert_eq!(one(root, "SELECT x FROM app.here").await, "1");
    refused(root, "SELECT x FROM here", "42P01").await;
    // The incrementally maintained one follows its base table.
    ok(root, "INSERT INTO app.t VALUES (4, 40)").await;
    assert_eq!(one(root, "SELECT count(*) FROM app.inc").await, "4");
    ok(root, "INSERT INTO t VALUES (5, 50)").await;
    assert_eq!(one(root, "SELECT count(*) FROM app.inc").await, "4");
    ok(root, "REFRESH MATERIALIZED VIEW app.mv").await;
    assert_eq!(one(root, "SELECT s FROM app.mv").await, "100");
    // A name is taken in its own schema only.
    refused(
        root,
        "CREATE MATERIALIZED VIEW app.mv AS SELECT 1 AS x",
        "42P07",
    )
    .await;
    refused(root, "CREATE TABLE app.mv (id INT)", "42P07").await;
    refused(
        root,
        "CREATE MATERIALIZED VIEW nowhere.mv AS SELECT 1 AS x",
        "3F000",
    )
    .await;
    refused(root, "REFRESH MATERIALIZED VIEW app.t", "42809").await;
    refused(root, "REFRESH MATERIALIZED VIEW app.nothing", "42P01").await;
    refused(root, "DROP TABLE app.mv", "42809").await;
    // The listings name it by its schema.
    assert_eq!(
        one(
            root,
            "SELECT string_agg(table_schema || '.' || table_name, ',' ORDER BY table_schema || '.' || table_name) \
             FROM information_schema.tables WHERE table_type = 'MATERIALIZED VIEW'",
        )
        .await,
        "app.here,app.inc,app.mv,public.mv"
    );
    assert_eq!(
        one(
            root,
            "SELECT string_agg(table_schema || '.' || table_name, ',' ORDER BY table_schema || '.' || table_name) \
             FROM information_schema.nusadb_matviews",
        )
        .await,
        "app.here,app.inc,app.mv,public.mv"
    );
    assert_eq!(
        one(
            root,
            "SELECT string_agg(schema || '.' || name, ',' ORDER BY schema || '.' || name) FROM nusadb_matviews",
        )
        .await,
        "app.here,app.inc,app.mv,public.mv"
    );
    // A comment, an owner and the privileges are the schema's view's.
    ok(root, "COMMENT ON MATERIALIZED VIEW app.mv IS 'sums'").await;
    assert_eq!(
        one(
            root,
            "SELECT object_schema || '.' || object_name FROM information_schema.nusadb_comments \
             WHERE object_type = 'MATERIALIZED VIEW'",
        )
        .await,
        "app.mv"
    );
    refused(&mut db.alice, "SELECT s FROM app.mv", "42501").await;
    let root = &mut db.root;
    ok(root, "GRANT USAGE ON SCHEMA app TO alice").await;
    ok(root, "GRANT SELECT ON app.mv TO alice").await;
    assert_eq!(one(&mut db.alice, "SELECT s FROM app.mv").await, "100");
    refused(&mut db.alice, "SELECT s FROM mv", "42501").await;
    refused(&mut db.alice, "REFRESH MATERIALIZED VIEW app.mv", "42501").await;
    let root = &mut db.root;
    ok(root, "ALTER MATERIALIZED VIEW app.mv OWNER TO alice").await;
    // The refresh reads as the owner, who needs to read the table.
    refused(&mut db.alice, "REFRESH MATERIALIZED VIEW app.mv", "42501").await;
    ok(&mut db.root, "GRANT SELECT ON app.t TO alice").await;
    ok(&mut db.alice, "REFRESH MATERIALIZED VIEW app.mv").await;
    let root = &mut db.root;
    // A rename keeps it in its schema.
    ok(root, "ALTER MATERIALIZED VIEW app.mv RENAME TO sums").await;
    assert_eq!(one(root, "SELECT s FROM app.sums").await, "100");
    assert_eq!(one(root, "SELECT s FROM mv").await, "1");
    // A table it reads is held, and goes with CASCADE.
    refused(root, "DROP TABLE app.t", "2BP01").await;
    ok(root, "DROP MATERIALIZED VIEW app.sums").await;
    assert_eq!(one(root, "SELECT s FROM mv").await, "1");
    ok(root, "DROP TABLE app.t CASCADE").await;
    refused(root, "SELECT * FROM app.inc", "42P01").await;
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM information_schema.nusadb_comments \
             WHERE object_type = 'MATERIALIZED VIEW'",
        )
        .await,
        "0"
    );
}

/// A durable engine over the log at `path`, opened as a server opens a database.
fn open_durable(path: &Path) -> Arc<dyn StorageEngine> {
    let engine = BtreeEngine::open(path).expect("open the engine");
    nusadb_sql::settle_incremental_views(&engine).expect("settle the incremental views");
    nusadb_sql::settle_materialized_views(&engine).expect("settle the materialized views");
    let engine: Arc<dyn StorageEngine> = Arc::new(engine);
    nusadb_sql::note_ambiguous_keys(&engine).expect("read the ambiguous keys");
    engine
}

/// Close `conn` and wait until the engine is held by `engine` alone.
async fn close(conn: Conn, engine: &Arc<dyn StorageEngine>) {
    drop(conn);
    // The session lets go of the engine on its own time, so wait on the clock, not on yields.
    for _ in 0..500 {
        if Arc::strong_count(engine) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(Arc::strong_count(engine), 1, "the session did not end");
}

/// Types, domains and materialized views of a schema are made and dropped with the transaction
/// that makes or drops them, and are read back from the log when the database opens again: the
/// committed ones under their schema, none of the rolled back ones.
#[tokio::test]
async fn schema_types_and_views_roll_back_and_survive_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    {
        let engine = open_durable(&path);
        let mut root = open(&engine, ROOT).await;
        for sql in [
            "CREATE SCHEMA app",
            "CREATE TABLE app.t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO app.t VALUES (1, 10)",
            "CREATE TYPE app.mood AS ENUM ('calm', 'busy')",
            "CREATE TYPE app.pair AS (a INT, b INT)",
            "CREATE TYPE app.nest AS (p app.pair)",
            "CREATE DOMAIN app.pos AS INT CHECK (VALUE > 0)",
            "CREATE TABLE app.u (m app.mood, p app.nest, d app.pos)",
            "INSERT INTO app.u VALUES ('busy', ROW(ROW(1, 2)), 3)",
            "CREATE MATERIALIZED VIEW app.mv WITH (incremental = true) AS \
             SELECT id, v FROM app.t",
            "CREATE TYPE mood AS ENUM ('sad')",
            // Rolled back: none of these is left.
            "BEGIN",
            "CREATE TYPE app.gone AS ENUM ('x')",
            "CREATE DOMAIN app.gone_d AS INT",
            "CREATE MATERIALIZED VIEW app.gone_mv AS SELECT 1 AS a",
            "ROLLBACK",
            // A drop rolled back leaves the type.
            "BEGIN",
            "DROP TABLE app.u",
            "DROP TYPE app.nest",
            "ROLLBACK",
        ] {
            ok(&mut root, sql).await;
        }
        for sql in [
            "SELECT 'x'::app.gone",
            "SELECT 1::app.gone_d",
            "SELECT * FROM app.gone_mv",
        ] {
            assert!(wire_session::run(&mut root, sql).await.is_err(), "{sql}");
        }
        close(root, &engine).await;
    }
    let engine = open_durable(&path);
    let mut root = open(&engine, ROOT).await;
    let root = &mut root;
    let row = ok(root, "SELECT m, p, d FROM app.u").await;
    assert_eq!(row.len(), 1);
    assert_eq!(row[0][0].as_deref(), Some("busy"));
    assert!(
        row[0][1].as_deref().is_some_and(|p| p.contains("1,2")),
        "{row:?}"
    );
    assert_eq!(row[0][2].as_deref(), Some("3"));
    refused(root, "INSERT INTO app.u VALUES ('sad', NULL, 1)", "22P02").await;
    refused(root, "INSERT INTO app.u VALUES ('calm', NULL, 0)", "23514").await;
    ok(root, "INSERT INTO app.t VALUES (2, 20)").await;
    assert_eq!(one(root, "SELECT count(*) FROM app.mv").await, "2");
    assert_eq!(one(root, "SELECT 'sad'::mood").await, "sad");
    ok(root, "SET search_path = app, public").await;
    assert_eq!(one(root, "SELECT 'calm'::mood").await, "calm");
    ok(root, "RESET search_path").await;
    for sql in [
        "CREATE TYPE app.gone AS ENUM ('x')",
        "CREATE DOMAIN app.gone_d AS INT",
        "CREATE MATERIALIZED VIEW app.gone_mv AS SELECT 1 AS a",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(
        one(
            root,
            "SELECT string_agg(user_defined_type_schema || '.' || user_defined_type_name, ',' \
             ORDER BY user_defined_type_name) FROM information_schema.user_defined_types",
        )
        .await,
        "app.nest,app.pair"
    );
    ok(root, "DROP SCHEMA app CASCADE").await;
    assert_eq!(one(root, "SELECT 'sad'::mood").await, "sad");
    refused(root, "SELECT 'calm'::app.mood", "42704").await;
}
