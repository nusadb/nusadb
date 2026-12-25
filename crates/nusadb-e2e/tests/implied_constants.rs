//! In a query with inner joins only, a column the `WHERE` fixes to a constant fixes every column
//! a join condition or an equality makes equal to it, so each joined table is read through its own
//! index on that column. The rows are the ones the query returns without the extra condition.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, run_as};

/// The `EXPLAIN` lines of `sql`.
async fn plan(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, &format!("EXPLAIN {sql}"))
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_default())
        .collect()
}

/// Three tables linked by `cid`, each indexed on it, and copies of them with no index.
async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE TABLE c (id INT PRIMARY KEY, name TEXT)",
        "INSERT INTO c SELECT g, 'n' || g FROM generate_series(1, 400) g",
        "CREATE TABLE o (id INT PRIMARY KEY, cid INT, amt INT)",
        "INSERT INTO o SELECT g, g % 400 + 1, g FROM generate_series(1, 4000) g",
        "INSERT INTO o VALUES (4001, NULL, 1)",
        "CREATE INDEX o_cid ON o (cid)",
        "CREATE TABLE p (id INT PRIMARY KEY, cid BIGINT, note TEXT)",
        "INSERT INTO p SELECT g, g % 400 + 1, 'p' || g FROM generate_series(1, 2000) g",
        "CREATE INDEX p_cid ON p (cid)",
        "CREATE TABLE c2 AS SELECT * FROM c",
        "CREATE TABLE o2 AS SELECT * FROM o",
        "CREATE TABLE p2 AS SELECT * FROM p",
        "ANALYZE",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn a_constant_reaches_the_tables_a_join_links() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for sql in [
        "SELECT * FROM o JOIN c ON c.id = o.cid WHERE c.id = 5",
        "SELECT * FROM o, c WHERE c.id = o.cid AND 7 = c.id",
    ] {
        let lines = plan(root, sql).await;
        assert!(
            lines.iter().any(|l| l.contains("IndexScan: o using o_cid")),
            "{sql}: {lines:?}"
        );
    }
}

#[tokio::test]
async fn the_implied_constant_keeps_the_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    let queries = [
        "SELECT o.id FROM o JOIN c ON c.id = o.cid WHERE c.id = 5 ORDER BY 1",
        "SELECT o.id FROM o, c WHERE c.id = o.cid AND 7 = c.id ORDER BY 1",
        "SELECT o.id, x.id FROM o JOIN c ON c.id = o.cid JOIN o x ON x.cid = c.id WHERE o.cid = 9 \
         ORDER BY 1, 2",
        "SELECT o.id FROM o JOIN c ON c.id = o.cid WHERE c.id = 5 AND o.cid = 6 ORDER BY 1",
        "SELECT o.id, p.id FROM o JOIN p ON p.cid = o.cid WHERE o.cid = 11 ORDER BY 1, 2",
        "SELECT o.id FROM o LEFT JOIN c ON c.id = o.cid WHERE c.id = 5 ORDER BY 1",
        "SELECT c.id FROM c LEFT JOIN o ON o.cid = c.id WHERE c.id = 5 AND o.id IS NULL ORDER BY 1",
        "SELECT o.id FROM o JOIN c ON c.id = o.cid WHERE c.id = NULL ORDER BY 1",
    ];
    for query in queries {
        let plain = query
            .replace("FROM o ", "FROM o2 o ")
            .replace("FROM o,", "FROM o2 o,")
            .replace("JOIN c ", "JOIN c2 c ")
            .replace(", c WHERE", ", c2 c WHERE")
            .replace("JOIN o x", "JOIN o2 x")
            .replace("JOIN p ", "JOIN p2 p ")
            .replace("FROM c ", "FROM c2 c ")
            .replace("JOIN o ON", "JOIN o2 o ON");
        assert_ne!(plain, query);
        for extended in [false, true] {
            let indexed = run_as(root, query, extended).await.unwrap();
            let full = run_as(root, &plain, extended).await.unwrap();
            assert_eq!(indexed, full, "{query}");
        }
    }
}
