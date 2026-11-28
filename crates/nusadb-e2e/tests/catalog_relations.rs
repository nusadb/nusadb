//! What `information_schema` says of materialized views, plain views and vector columns: a
//! materialized view is listed in `information_schema.tables` as `MATERIALIZED VIEW`, and a vector
//! column reports its dimension as its declared length.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one};

async fn setup(root: &mut Conn) {
    ok(
        root,
        "CREATE TABLE c (id INT PRIMARY KEY, name TEXT NOT NULL, amt NUMERIC(8,2))",
    )
    .await;
    ok(
        root,
        "CREATE VIEW v_c AS SELECT id, name, amt * 2 AS dbl, 'x'::text AS k FROM c",
    )
    .await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW mv_c AS SELECT id, name, count(*) AS n FROM c GROUP BY id, name",
    )
    .await;
}

#[tokio::test]
async fn a_materialized_view_is_listed_as_one() {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "CREATE TABLE app.mv_c (a INT)").await;
    let listed = "SELECT string_agg(table_schema || '.' || table_name || ':' || table_type, ',' \
                  ORDER BY table_schema, table_name) FROM information_schema.tables";
    // A table of the same name in another schema is a table.
    let want = "app.mv_c:BASE TABLE,public.c:BASE TABLE,public.mv_c:MATERIALIZED VIEW";
    assert_eq!(one(&mut db.root, listed).await, want);
    // Every role reads the same list, as it does for tables.
    assert_eq!(one(&mut db.alice, listed).await, want);
    ok(&mut db.root, "ALTER MATERIALIZED VIEW mv_c RENAME TO mv_d").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT table_type FROM information_schema.tables WHERE table_name = 'mv_d'"
        )
        .await,
        "MATERIALIZED VIEW"
    );
    ok(&mut db.root, "DROP MATERIALIZED VIEW mv_d").await;
    ok(&mut db.root, "CREATE TABLE mv_d (a INT)").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT table_type FROM information_schema.tables WHERE table_name = 'mv_d'"
        )
        .await,
        "BASE TABLE"
    );
}

/// A `VECTOR(n)` column reports `vector` and its dimension in `character_maximum_length`, the
/// length a type is declared with.
#[tokio::test]
async fn a_vector_columns_dimension_is_its_declared_length() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(
        root,
        "CREATE TABLE vt (id INT, emb VECTOR(4), name VARCHAR(7))",
    )
    .await;
    let reflect = "SELECT string_agg(table_name || '.' || column_name || ':' || data_type || ':' \
                   || coalesce(CAST(character_maximum_length AS TEXT), '-') || ':' || \
                   coalesce(CAST(numeric_precision AS TEXT), '-'), ',' ORDER BY table_name, \
                   ordinal_position) FROM information_schema.columns WHERE table_name = 'vt'";
    assert_eq!(
        one(root, reflect).await,
        "vt.id:integer:-:-,vt.emb:vector:4:-,vt.name:character varying:7:-"
    );
}
