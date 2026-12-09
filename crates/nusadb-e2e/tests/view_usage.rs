//! `information_schema.view_table_usage` and `view_column_usage` list what each plain view's own
//! text reads, resolved by schema the way the engine reads the view, and follow drops.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok};

async fn lines(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.clone().unwrap_or_else(|| "-".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

const TABLES: &str = "SELECT view_schema, view_name, table_schema, table_name \
                      FROM information_schema.view_table_usage ORDER BY 1, 2, 3, 4";
const COLUMNS: &str = "SELECT view_name, table_schema, table_name, column_name \
                       FROM information_schema.view_column_usage ORDER BY 1, 2, 3, 4";

#[tokio::test]
async fn views_list_what_they_read_by_schema() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "GRANT CREATE, USAGE ON SCHEMA app TO owner").await;
    for sql in [
        "CREATE TABLE t (id INT, a INT, b TEXT)",
        "CREATE TABLE app.t (id INT, z INT)",
        "CREATE VIEW v1 AS SELECT id, a FROM t WHERE b IS NOT NULL",
        "CREATE VIEW app.v2 AS SELECT x.id, y.z FROM public.t x JOIN app.t y ON x.id = y.id",
        "CREATE VIEW v3 AS SELECT * FROM v1",
        "CREATE VIEW v4 AS SELECT 't' AS t, (SELECT count(*) FROM app.t) AS n",
    ] {
        ok(&mut db.owner, sql).await;
    }
    assert_eq!(
        lines(&mut db.owner, TABLES).await,
        [
            "app|v2|app|t",
            "app|v2|public|t",
            "public|v1|public|t",
            "public|v3|public|v1",
            "public|v4|app|t",
        ]
    );
    assert_eq!(
        lines(&mut db.owner, COLUMNS).await,
        [
            "v1|public|t|a",
            "v1|public|t|b",
            "v1|public|t|id",
            "v2|app|t|id",
            "v2|app|t|z",
            "v2|public|t|id",
        ]
    );
    // A role sees the usage of the views it owns.
    assert!(lines(&mut db.alice, TABLES).await.is_empty());
    assert_eq!(lines(&mut db.root, TABLES).await.len(), 5);
    // Drops are followed.
    ok(&mut db.owner, "DROP VIEW v3").await;
    assert!(
        !lines(&mut db.owner, TABLES)
            .await
            .iter()
            .any(|r| r.contains("|v3|"))
    );
    ok(&mut db.owner, "DROP TABLE app.t CASCADE").await;
    assert_eq!(lines(&mut db.owner, TABLES).await, ["public|v1|public|t"]);
}
