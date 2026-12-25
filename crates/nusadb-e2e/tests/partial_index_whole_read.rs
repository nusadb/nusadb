//! A `WHERE` that implies a partial index's predicate but bounds no key reads the whole partial
//! index when its predicate keeps few rows, instead of the whole table. The rows are the ones the
//! same query returns over a copy of the table with no index.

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

/// A table with one row in a hundred pending, partial indexes over the pending and the rare rows
/// (one keyed on a nullable column holding NULLs), and a copy with no index.
async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE TABLE jobs (id INT PRIMARY KEY, status TEXT, due INT, kind TEXT)",
        "INSERT INTO jobs SELECT g, CASE WHEN g % 100 = 0 THEN 'pending' ELSE 'done' END, \
         CASE WHEN g % 300 = 0 THEN NULL ELSE g END, \
         CASE WHEN g % 500 = 0 THEN 'rare' ELSE 'common' END FROM generate_series(1, 20000) g",
        "CREATE INDEX jobs_pending ON jobs (due) WHERE status = 'pending'",
        "CREATE INDEX jobs_rare ON jobs (id) WHERE kind = 'rare'",
        "CREATE INDEX jobs_common ON jobs (id) WHERE kind = 'common'",
        "CREATE TABLE jobs2 AS SELECT * FROM jobs",
        "ANALYZE",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn a_where_that_repeats_the_predicate_reads_the_partial_index() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (filter, index) in [
        ("status = 'pending'", "jobs_pending"),
        ("'pending' = status AND id % 2 = 0", "jobs_pending"),
        ("kind = 'rare'", "jobs_rare"),
        ("kind IN ('rare')", "jobs_rare"),
    ] {
        let sql = format!("SELECT id FROM jobs WHERE {filter}");
        let lines = plan(root, &sql).await;
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("IndexScan: jobs using {index}"))),
            "{sql}: {lines:?}"
        );
    }
    // A predicate that keeps most rows, or one the WHERE does not imply, keeps the full scan.
    for filter in ["kind = 'common'", "kind <> 'rare'", "status = 'done'"] {
        let sql = format!("SELECT id FROM jobs WHERE {filter}");
        let lines = plan(root, &sql).await;
        assert!(
            lines.iter().any(|l| l.contains("SeqScan: jobs")),
            "{sql}: {lines:?}"
        );
    }
}

#[tokio::test]
async fn the_whole_partial_index_read_keeps_the_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for sql in [
        "UPDATE jobs SET status = 'pending' WHERE id = 7",
        "UPDATE jobs2 SET status = 'pending' WHERE id = 7",
        "DELETE FROM jobs WHERE id = 600",
        "DELETE FROM jobs2 WHERE id = 600",
    ] {
        ok(root, sql).await;
    }
    for query in [
        "SELECT id, due FROM jobs WHERE status = 'pending' ORDER BY id",
        "SELECT count(*), count(due) FROM jobs WHERE status = 'pending'",
        "SELECT id FROM jobs WHERE 'pending' = status AND id % 2 = 0 ORDER BY id",
        "SELECT id FROM jobs WHERE kind = 'rare' ORDER BY id",
        "SELECT id FROM jobs WHERE kind = 'rare' AND status = 'pending' ORDER BY id",
    ] {
        let plain = query.replace("FROM jobs ", "FROM jobs2 ");
        assert_ne!(plain, query);
        for extended in [false, true] {
            let indexed = run_as(root, query, extended).await.unwrap();
            let full = run_as(root, &plain, extended).await.unwrap();
            assert_eq!(indexed, full, "{query}");
        }
    }
}
