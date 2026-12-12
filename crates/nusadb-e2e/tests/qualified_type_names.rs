//! Types, domains and materialized views live in the default schema. Every statement that names
//! one takes it bare or with `public.`, and a name in any other schema is refused with `0A000`,
//! saying where these objects live, rather than reported as a syntax error or a missing object.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused, run};

const NOT_SUPPORTED: &str = "0A000";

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
async fn a_type_domain_or_materialized_view_in_another_schema_is_refused_as_such() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (id INT)",
        "CREATE TYPE app AS ENUM ('kept')",
        "CREATE TYPE mood AS ENUM ('x')",
        "CREATE DOMAIN pos AS INT",
        "CREATE TABLE tt (id INT)",
    ] {
        ok(root, sql).await;
    }
    for sql in [
        "CREATE TYPE app.mood AS ENUM ('x')",
        "CREATE TYPE app.pair AS (a INT)",
        "CREATE TYPE pair AS (m app.mood)",
        "CREATE DOMAIN app.pos AS INT",
        "CREATE TABLE t2 (m app.mood)",
        "CREATE TABLE app.t2 (m app.mood)",
        "ALTER TABLE tt ADD COLUMN m app.mood",
        "SELECT 'x'::app.mood",
        "SELECT CAST('x' AS app.mood)",
        "SELECT 'x'::information_schema.mood",
        "COMMENT ON TYPE app.mood IS 'x'",
        "COMMENT ON DOMAIN app.pos IS 'x'",
        "ALTER TYPE app.mood OWNER TO alice",
        "ALTER DOMAIN app.pos OWNER TO alice",
        "DROP TYPE app.mood",
        "DROP TYPE IF EXISTS app.mood",
        "DROP TYPE information_schema.mood",
        "DROP DOMAIN app.pos",
        "DROP DOMAIN IF EXISTS app.pos",
        "CREATE MATERIALIZED VIEW app.mv AS SELECT 1 AS x",
        "COMMENT ON MATERIALIZED VIEW app.mv IS 'x'",
    ] {
        refused(root, sql, NOT_SUPPORTED).await;
    }
    // Nothing was made, and the type named like the schema is still there.
    assert_eq!(one(root, "SELECT 'kept'::app").await, "kept");
    assert!(run(root, "SELECT * FROM t2").await.is_err());
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM information_schema.columns WHERE table_name = 'tt'"
        )
        .await,
        "1"
    );
    // A materialized view statement naming one that cannot exist finds nothing.
    for sql in [
        "REFRESH MATERIALIZED VIEW app.mv",
        "DROP MATERIALIZED VIEW app.mv",
    ] {
        refused(root, sql, "42P01").await;
    }
    ok(root, "DROP MATERIALIZED VIEW IF EXISTS app.mv").await;
}
