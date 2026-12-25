//! A comparison of an indexed column with `now()`, `current_date` or another stable expression is
//! read through the index once the statement runs and the bound has its value, as the same bound
//! written as a constant is. The rows are the ones the same query returns over a copy of the table
//! with no index.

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

/// Rows due a minute apart around now, indexed on the due time and the day, and a copy with no
/// index.
async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE TABLE jobs (id INT PRIMARY KEY, due_at TIMESTAMPTZ NOT NULL, d DATE, note TEXT)",
        "INSERT INTO jobs SELECT g, now() + (g - 10000) * interval '1 minute', \
         current_date + (g / 100 - 50), 'n' || g FROM generate_series(1, 20000) g",
        "CREATE INDEX jobs_due ON jobs (due_at)",
        "CREATE INDEX jobs_d ON jobs (d)",
        "CREATE TABLE jobs2 AS SELECT * FROM jobs",
        "ANALYZE",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn a_stable_bound_is_read_through_the_index() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (filter, index) in [
        ("due_at < now() - interval '6 days'", "jobs_due"),
        (
            "due_at BETWEEN now() AND now() + interval '1 hour'",
            "jobs_due",
        ),
        ("now() - interval '6 days' > due_at", "jobs_due"),
        ("d = current_date", "jobs_d"),
        ("d = current_date AND note LIKE 'n%'", "jobs_d"),
    ] {
        let sql = format!("SELECT id, note FROM jobs WHERE {filter}");
        let lines = plan(root, &sql).await;
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("IndexScan: jobs using {index}"))),
            "{sql}: {lines:?}"
        );
    }
    // Volatile bounds and bounds that keep most rows stay full scans.
    for filter in [
        "due_at < clock_timestamp() - interval '6 days'",
        "due_at < now() - interval '6 days' AND random() < 2",
        "due_at > now() - interval '1 year'",
    ] {
        let sql = format!("SELECT id FROM jobs WHERE {filter}");
        let lines = plan(root, &sql).await;
        assert!(
            lines.iter().any(|l| l.contains("SeqScan: jobs")),
            "{sql}: {lines:?}"
        );
    }
}

#[tokio::test]
async fn the_index_read_keeps_the_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    let queries = [
        "SELECT id FROM jobs WHERE due_at < now() - interval '6 days' ORDER BY id",
        "SELECT count(*) FROM jobs WHERE due_at <= now() - interval '6 days'",
        "SELECT id, note FROM jobs WHERE due_at BETWEEN now() AND now() + interval '1 hour' \
         ORDER BY id",
        "SELECT id FROM jobs WHERE now() + interval '2 hours' >= due_at AND due_at > now() \
         ORDER BY id",
        "SELECT note FROM jobs WHERE d = current_date ORDER BY note",
        "SELECT id FROM jobs WHERE d = current_date AND id % 3 = 0 ORDER BY id",
        "SELECT id FROM jobs WHERE d = current_date + 1000 ORDER BY id",
        "SELECT d, count(*) FROM jobs WHERE d >= current_date - 2 AND d < current_date + 2 \
         GROUP BY d ORDER BY d",
    ];
    for query in queries {
        let plain = query.replace("FROM jobs ", "FROM jobs2 ");
        assert_ne!(plain, query);
        for extended in [false, true] {
            let indexed = run_as(root, query, extended).await.unwrap();
            let full = run_as(root, &plain, extended).await.unwrap();
            assert_eq!(indexed, full, "{query}");
        }
    }
    // Inside a transaction the index bound and the `WHERE` both read the transaction's `now()`, and
    // a row the transaction writes is found through the index.
    ok(root, "BEGIN").await;
    let q = "SELECT count(*) FROM jobs WHERE due_at < now() - interval '6 days'";
    let before = ok(root, q).await;
    ok(
        root,
        "INSERT INTO jobs VALUES (30000, now() - interval '7 days', NULL, 'late')",
    )
    .await;
    let after = ok(root, q).await;
    ok(root, "COMMIT").await;
    let count =
        |rows: &[Vec<Option<String>>]| -> i64 { rows[0][0].as_deref().unwrap().parse().unwrap() };
    assert_eq!(count(&after), count(&before) + 1);
}
