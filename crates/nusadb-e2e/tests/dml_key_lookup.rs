//! `UPDATE` and `DELETE` whose `WHERE` gives the key as a list or as an uncorrelated subquery
//! (`WHERE id IN (SELECT ...)`, `id = ANY (ARRAY[...])`) find their rows through the key's unique
//! index, and `EXPLAIN` shows how the rows are found. The rows changed are the ones the same
//! statement changes in a copy of the table with no index.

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

/// A large table keyed on `id`, a copy of it with no index, and a small table naming some keys.
async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE TABLE big (id INT PRIMARY KEY, status TEXT, n INT)",
        "INSERT INTO big SELECT g, 'new', 0 FROM generate_series(1, 20000) g",
        "CREATE TABLE big2 (id INT, status TEXT, n INT)",
        "INSERT INTO big2 SELECT * FROM big",
        "CREATE TABLE small (id INT PRIMARY KEY, big_id INT)",
        "INSERT INTO small VALUES (1, 100), (2, 200), (3, 300), (4, NULL), (5, 200), (6, 99999)",
        "ANALYZE",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn explain_shows_how_the_rows_are_found() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (sql, access) in [
        (
            "UPDATE big SET status = 'done' WHERE id IN (SELECT big_id FROM small)",
            "IndexScan: big using big_pkey (keys from a subquery)",
        ),
        (
            "DELETE FROM big WHERE id IN (SELECT big_id FROM small WHERE id < 3)",
            "IndexScan: big using big_pkey (keys from a subquery)",
        ),
        (
            "UPDATE big SET n = n + 1 WHERE id IN (5, 7, 9)",
            "IndexScan: big using big_pkey (3 keys)",
        ),
        (
            "DELETE FROM big WHERE id = ANY (ARRAY[5, 7])",
            "IndexScan: big using big_pkey (2 keys)",
        ),
        (
            "UPDATE big SET n = 1 WHERE id = 5",
            "IndexScan: big using big_pkey",
        ),
        ("UPDATE big SET n = 1 WHERE n = 5", "SeqScan: big"),
        ("DELETE FROM big", "SeqScan: big"),
    ] {
        let lines = plan(root, sql).await;
        assert!(lines.iter().any(|l| l.trim() == access), "{sql}: {lines:?}");
    }
    let lines = plan(
        root,
        "UPDATE big SET status = 'done' WHERE id IN (SELECT big_id FROM small)",
    )
    .await;
    assert!(
        lines.iter().any(|l| l.contains("SubPlan (once)")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn the_key_lookup_changes_the_same_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    let statements = [
        "UPDATE big SET status = 'done' WHERE id IN (SELECT big_id FROM small)",
        "UPDATE big SET n = n + 1 WHERE id IN (SELECT big_id FROM small WHERE id > 1) AND n < 5",
        "UPDATE big SET n = n + 10 WHERE id IN (5, 7, 9, NULL, 7)",
        "UPDATE big SET n = (SELECT count(*) FROM small) WHERE id = ANY (ARRAY[11, 12])",
        "DELETE FROM big WHERE id IN (SELECT big_id + 1 FROM small)",
        "DELETE FROM big WHERE id = ANY (ARRAY[20, 21, 99999])",
        "DELETE FROM big WHERE id IN (SELECT big_id FROM small WHERE id > 100)",
        "UPDATE big SET n = -1 WHERE id NOT IN (SELECT id FROM small) AND id < 10",
    ];
    for extended in [false, true] {
        for statement in statements {
            let copy = statement
                .replace("UPDATE big ", "UPDATE big2 ")
                .replace("DELETE FROM big ", "DELETE FROM big2 ");
            assert_ne!(copy, statement);
            let indexed = run_as(root, statement, extended).await.unwrap();
            let full = run_as(root, &copy, extended).await.unwrap();
            assert_eq!(indexed, full, "{statement}");
        }
        let left = ok(root, "SELECT id, status, n FROM big ORDER BY id").await;
        let right = ok(root, "SELECT id, status, n FROM big2 ORDER BY id").await;
        assert_eq!(left, right, "extended {extended}");
    }
}
