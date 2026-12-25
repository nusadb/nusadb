//! An inner join of a few rows to a large table on a key the large table's index leads with looks
//! up the few rows' keys in that index instead of reading the large table in full. The rows are the
//! ones the same join returns over a copy of the large table with no index.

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

/// A large table keyed on `id` and indexed on `k`, a copy of it with no index, a small table
/// naming some of its keys (one missing, one NULL, two repeated) and a medium one naming many.
async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE TABLE big (id INT PRIMARY KEY, k INT, status TEXT)",
        "INSERT INTO big SELECT g, g % 500, CASE WHEN g % 3 = 0 THEN 'a' ELSE 'b' END \
         FROM generate_series(1, 30000) g",
        "CREATE INDEX big_k ON big (k)",
        "CREATE TABLE big2 AS SELECT * FROM big",
        "CREATE TABLE small (id INT PRIMARY KEY, big_id INT, k INT, wide BIGINT)",
        "INSERT INTO small VALUES (1, 100, 7, 100), (2, 200, 7, 200), (3, 99999, 9, 3), \
         (4, NULL, NULL, 4), (5, 200, 8, 5)",
        "CREATE TABLE medium (id INT PRIMARY KEY, big_id INT)",
        "INSERT INTO medium SELECT g, g * 3 FROM generate_series(1, 2000) g",
        "ANALYZE",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn a_few_keys_are_looked_up_in_the_large_tables_index() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (sql, index) in [
        (
            "SELECT b.status FROM small s JOIN big b ON b.id = s.big_id",
            "big_pkey",
        ),
        (
            "SELECT b.id FROM small s JOIN big b ON s.big_id = b.id WHERE b.status = 'a'",
            "big_pkey",
        ),
        ("SELECT b.id FROM small s JOIN big b ON b.k = s.k", "big_k"),
    ] {
        let lines = plan(root, sql).await;
        assert!(
            lines.iter().any(|l| l.trim().starts_with(&format!(
                "IndexScan: big using {index} (keys from the other side)"
            ))),
            "{sql}: {lines:?}"
        );
    }
    // A left join, keys of another type, and an input estimated larger than the lookup allows read
    // the whole table.
    for sql in [
        "SELECT b.id FROM small s LEFT JOIN big b ON b.id = s.big_id",
        "SELECT b.id FROM small s JOIN big b ON b.id = s.wide",
        "SELECT b.id FROM medium m JOIN big b ON b.id = m.big_id",
    ] {
        let lines = plan(root, sql).await;
        assert!(
            lines.iter().any(|l| l.trim().starts_with("SeqScan: big")),
            "{sql}: {lines:?}"
        );
    }
}

#[tokio::test]
async fn the_looked_up_join_returns_the_same_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for query in [
        "SELECT s.id, b.id, b.status FROM small s JOIN big b ON b.id = s.big_id ORDER BY 1, 2",
        "SELECT b.id FROM small s JOIN big b ON s.big_id = b.id WHERE b.status = 'a' ORDER BY 1",
        "SELECT s.id, b.id FROM small s JOIN big b ON b.k = s.k ORDER BY 1, 2",
        "SELECT count(*) FROM small s JOIN big b ON b.k = s.k AND b.id > s.id * 1000",
        "SELECT s.id, b.id FROM small s JOIN big b ON b.id = s.big_id WHERE s.id > 10 ORDER BY 1",
        "SELECT m.id FROM medium m JOIN big b ON b.id = m.big_id WHERE m.id < 4 ORDER BY 1",
    ] {
        let plain = query.replace("JOIN big b", "JOIN big2 b");
        assert_ne!(plain, query);
        for extended in [false, true] {
            let indexed = run_as(root, query, extended).await.unwrap();
            let full = run_as(root, &plain, extended).await.unwrap();
            assert_eq!(indexed, full, "{query}");
        }
    }
}
