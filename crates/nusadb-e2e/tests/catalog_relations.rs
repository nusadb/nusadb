//! What `information_schema` says of materialized views, plain views and vector columns: a
//! materialized view is listed in `information_schema.tables` as `MATERIALIZED VIEW`, a vector
//! column reports its dimension as its declared length, `nusadb_matviews` names each materialized
//! view's schema, and `SHOW COLUMNS` refuses a plain view naming the view alone.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_wire::{BackendMessage, FrontendMessage};
use wire_session::{Conn, DENIED, Db, next, ok, one, refused, send};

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
    let listed = "SELECT coalesce(string_agg(table_schema || '.' || table_name || ':' || \
                  table_type, ',' ORDER BY table_schema, table_name), '') \
                  FROM information_schema.tables";
    // A table of the same name in another schema is a table; a plain view is a view.
    let want = "app.mv_c:BASE TABLE,public.c:BASE TABLE,public.mv_c:MATERIALIZED VIEW,\
                public.v_c:VIEW";
    assert_eq!(one(&mut db.root, listed).await, want);
    // A role is listed the tables and materialized views it holds a privilege on, and no other.
    assert_eq!(one(&mut db.alice, listed).await, "");
    ok(&mut db.root, "GRANT SELECT ON mv_c TO alice").await;
    assert_eq!(
        one(&mut db.alice, listed).await,
        "public.mv_c:MATERIALIZED VIEW"
    );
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

/// `nusadb_matviews` has a `schema` column, `public` for every materialized view, the schema they
/// all live in; the catalog's stored rows keep their two columns.
#[tokio::test]
async fn the_materialized_view_catalog_names_each_views_schema() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    // Never written to: there, and empty.
    assert!(ok(root, "SELECT * FROM nusadb_matviews").await.is_empty());
    setup(root).await;
    ok(root, "CREATE MATERIALIZED VIEW mv_two AS SELECT 2 AS a").await;
    let rows = ok(root, "SELECT * FROM nusadb_matviews ORDER BY name").await;
    let got: Vec<String> = rows
        .iter()
        .map(|r| {
            format!(
                "{}|{}|{}",
                r[0].as_deref().unwrap(),
                r[1].as_deref().unwrap().starts_with("SELECT "),
                r[2].as_deref().unwrap()
            )
        })
        .collect();
    assert_eq!(got, ["mv_c|true|public", "mv_two|true|public"]);
    for sql in [
        "SELECT schema, name FROM public.nusadb_matviews WHERE name = 'mv_two'",
        "SELECT m.schema, m.name FROM nusadb_matviews AS m WHERE m.name = 'mv_two'",
        "SELECT m.schema, m.name FROM (VALUES (1)) AS v(x) JOIN nusadb_matviews m ON m.name = 'mv_two'",
        "WITH x AS (SELECT schema, name FROM nusadb_matviews) SELECT * FROM x WHERE name = 'mv_two'",
        "SELECT schema, name FROM (SELECT * FROM nusadb_matviews) q WHERE name = 'mv_two'",
    ] {
        let rows = ok(root, sql).await;
        assert_eq!(rows.len(), 1, "`{sql}`");
        let pair: Vec<&str> = rows[0].iter().map(|v| v.as_deref().unwrap()).collect();
        assert_eq!(pair, ["public", "mv_two"], "`{sql}`");
    }
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM nusadb_matviews WHERE name IN (SELECT name FROM \
             nusadb_matviews WHERE schema = 'public')"
        )
        .await,
        "2"
    );
    // A source of UPDATE ... FROM reads it the same way.
    ok(
        root,
        "UPDATE c SET name = m.schema FROM nusadb_matviews m WHERE m.name = 'mv_two'",
    )
    .await;
    // Only a superuser reads it, as any nusadb_* catalog.
    refused(&mut db.alice, "SELECT * FROM nusadb_matviews", DENIED).await;
    refused(
        &mut db.alice,
        "SELECT schema FROM public.nusadb_matviews",
        DENIED,
    )
    .await;
    // No other schema holds it.
    refused(root, "SELECT * FROM app.nusadb_matviews", "42P01").await;
}

/// The SQLSTATE and message `sql` is refused with.
async fn refusal(conn: &mut Conn, sql: &str) -> (String, String) {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut refused = None;
    loop {
        match next(conn).await {
            BackendMessage::Error { code, message } => refused = Some((code, message)),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.unwrap_or_else(|| panic!("`{sql}` was not refused"))
}

/// `SHOW COLUMNS` lists the columns of a plain view, as `SELECT *` from it reads them, to a role
/// that holds a privilege on the view and may read it; any other role is refused with `42501`
/// naming the view and nothing it reads.
#[tokio::test]
async fn show_columns_lists_a_plain_views_columns_naming_the_view_alone() {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    let check = |code: &str, message: &str, sql: &str| {
        assert_eq!(code, "42501", "`{sql}`: {message}");
        assert!(message.contains("v_c"), "`{sql}` said {message:?}");
        assert!(
            !message.contains("public.c") && !message.contains("`c`"),
            "`{sql}` named the view's table: {message:?}"
        );
    };
    let sqls = [
        "SHOW COLUMNS FROM v_c",
        "SHOW COLUMNS FROM public.v_c",
        "DESCRIBE v_c",
    ];
    for sql in sqls {
        assert_eq!(
            ok(&mut db.root, sql).await.len(),
            4,
            "`{sql}` should list the view's four columns"
        );
    }
    for grant in [
        "",
        "GRANT SELECT ON c TO alice",
        "REVOKE SELECT ON c FROM alice",
        "GRANT SELECT ON v_c TO alice",
    ] {
        if !grant.is_empty() {
            ok(&mut db.root, grant).await;
        }
        for sql in sqls {
            let (code, message) = refusal(&mut db.alice, sql).await;
            check(&code, &message, sql);
        }
    }
    // With SELECT on the view and on its table, the role reads the view and its columns.
    ok(&mut db.root, "GRANT SELECT ON c TO alice").await;
    assert_eq!(ok(&mut db.alice, "SHOW COLUMNS FROM v_c").await.len(), 4);
    // A materialized view answers as a table does, to a role with a privilege on it.
    assert_eq!(ok(&mut db.root, "SHOW COLUMNS FROM mv_c").await.len(), 3);
    refused(&mut db.alice, "SHOW COLUMNS FROM mv_c", DENIED).await;
    ok(&mut db.root, "GRANT SELECT ON mv_c TO alice").await;
    assert_eq!(ok(&mut db.alice, "SHOW COLUMNS FROM mv_c").await.len(), 3);
}
