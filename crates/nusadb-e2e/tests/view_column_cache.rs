//! The columns of a view in `information_schema.columns` follow every change that can change them,
//! read after read: a change to a table or a view it reads, a replaced view, a rolled-back change,
//! a change made by another session, and a table made again under its name.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, session};

/// `view.column|data_type` of the columns of the views `v` and `w`, in order.
async fn view_columns(conn: &mut Conn) -> Vec<String> {
    ok(
        conn,
        "SELECT table_name, column_name, data_type FROM information_schema.columns \
         WHERE table_name IN ('v', 'w') ORDER BY table_name, ordinal_position",
    )
    .await
    .into_iter()
    .map(|row| {
        let cells: Vec<String> = row.into_iter().map(Option::unwrap_or_default).collect();
        format!("{}.{}|{}", cells[0], cells[1], cells[2])
    })
    .collect()
}

#[tokio::test]
async fn view_columns_follow_each_change() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE t (a INT, b TEXT)",
        "CREATE VIEW v AS SELECT a, a + 1 AS a1, b FROM t",
        "CREATE VIEW w AS SELECT a1 FROM v",
    ] {
        ok(root, sql).await;
    }
    let first = ["v.a|integer", "v.a1|integer", "v.b|text", "w.a1|integer"];
    assert_eq!(view_columns(root).await, first);
    assert_eq!(view_columns(root).await, first, "read again");

    ok(root, "ALTER TABLE t ALTER COLUMN a TYPE BIGINT").await;
    assert_eq!(
        view_columns(root).await,
        ["v.a|bigint", "v.a1|bigint", "v.b|text", "w.a1|bigint"]
    );

    ok(
        root,
        "CREATE OR REPLACE VIEW v AS SELECT a, CAST(a AS NUMERIC(6, 1)) AS a1, b, 1 AS extra FROM t",
    )
    .await;
    assert_eq!(
        view_columns(root).await,
        [
            "v.a|bigint",
            "v.a1|numeric",
            "v.b|text",
            "v.extra|integer",
            "w.a1|numeric"
        ]
    );

    // A change rolled back leaves the columns as they were.
    let before = view_columns(root).await;
    ok(root, "BEGIN").await;
    ok(root, "ALTER TABLE t ALTER COLUMN b TYPE VARCHAR(9)").await;
    assert_eq!(view_columns(root).await[2], "v.b|character varying");
    ok(root, "ROLLBACK").await;
    assert_eq!(view_columns(root).await, before);

    // A change made by one session shows in the next read of another.
    let mut other = session(&db, "nusadb-root").await;
    assert_eq!(view_columns(&mut other).await, before);
    ok(&mut db.root, "ALTER TABLE t ALTER COLUMN b TYPE VARCHAR(9)").await;
    assert_eq!(view_columns(&mut other).await[2], "v.b|character varying");
    assert_eq!(view_columns(&mut db.root).await[2], "v.b|character varying");

    // A table dropped and made again under its name with other types.
    ok(&mut db.root, "DROP VIEW w").await;
    ok(&mut db.root, "DROP VIEW v").await;
    ok(&mut db.root, "DROP TABLE t").await;
    ok(&mut db.root, "CREATE TABLE t (a SMALLINT, b DATE)").await;
    ok(&mut db.root, "CREATE VIEW v AS SELECT a, b FROM t").await;
    assert_eq!(
        view_columns(&mut db.root).await,
        ["v.a|smallint", "v.b|date"]
    );
}
