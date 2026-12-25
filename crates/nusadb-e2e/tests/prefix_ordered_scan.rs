//! `WHERE a = x ORDER BY b LIMIT n` over an index on `(a, b)` reads the first `n` rows of that
//! prefix in index order, forward or backward, instead of reading the whole prefix and sorting it.
//! The rows are the ones the same query returns over a copy of the table with no index.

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

/// A table of rows per tenant indexed on `(tenant, id)`, and a copy of it with no index.
async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE TABLE ev (id INT NOT NULL, tenant INT NOT NULL, at INT NOT NULL, note TEXT, \
         PRIMARY KEY (id))",
        "INSERT INTO ev SELECT g, g % 20, (g * 7919) % 5000, 'n' || g \
         FROM generate_series(1, 5000) g",
        "CREATE INDEX ev_tenant_id ON ev (tenant, id)",
        "CREATE INDEX ev_tenant_at_id ON ev (tenant, at, id)",
        "CREATE TABLE ev2 AS SELECT * FROM ev",
        "ANALYZE",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn a_fixed_prefix_is_read_in_index_order_up_to_the_limit() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (sql, index) in [
        (
            "SELECT id FROM ev WHERE tenant = 3 ORDER BY id LIMIT 10",
            "ev_tenant_id",
        ),
        (
            "SELECT id FROM ev WHERE tenant = 3 ORDER BY id DESC LIMIT 10",
            "ev_tenant_id",
        ),
        (
            "SELECT id FROM ev WHERE 4 = tenant ORDER BY at, id LIMIT 5 OFFSET 2",
            "ev_tenant_at_id",
        ),
        (
            "SELECT id FROM ev WHERE tenant = 4 AND at = 9 ORDER BY id DESC LIMIT 3",
            "ev_tenant_at_id",
        ),
    ] {
        let lines = plan(root, sql).await;
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("IndexScan: ev using {index}"))),
            "{sql}: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("Sort")),
            "{sql}: {lines:?}"
        );
    }
}

#[tokio::test]
async fn the_capped_prefix_read_keeps_the_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    ok(
        root,
        "INSERT INTO ev VALUES (5001, 3, 1, NULL), (5002, 21, 2, 'x')",
    )
    .await;
    ok(
        root,
        "INSERT INTO ev2 VALUES (5001, 3, 1, NULL), (5002, 21, 2, 'x')",
    )
    .await;
    ok(
        root,
        "DELETE FROM ev WHERE id BETWEEN 40 AND 400 AND tenant = 3",
    )
    .await;
    ok(
        root,
        "DELETE FROM ev2 WHERE id BETWEEN 40 AND 400 AND tenant = 3",
    )
    .await;
    for query in [
        "SELECT id FROM ev WHERE tenant = 3 ORDER BY id LIMIT 10",
        "SELECT id, note FROM ev WHERE tenant = 3 ORDER BY id DESC LIMIT 10",
        "SELECT id FROM ev WHERE tenant = 4 ORDER BY at, id LIMIT 5 OFFSET 2",
        "SELECT id FROM ev WHERE tenant = 4 AND at = 9 ORDER BY id DESC LIMIT 3",
        "SELECT id FROM ev WHERE tenant = 21 ORDER BY id LIMIT 10",
        "SELECT id FROM ev WHERE tenant = 99 ORDER BY id LIMIT 10",
        "SELECT id FROM ev WHERE tenant = 3 AND note IS NULL ORDER BY id LIMIT 10",
        "SELECT id FROM ev WHERE tenant = 3.5 ORDER BY id LIMIT 10",
        "SELECT id FROM ev WHERE tenant = 3 ORDER BY id LIMIT 10000",
    ] {
        let plain = query.replace("FROM ev ", "FROM ev2 ");
        for extended in [false, true] {
            let indexed = run_as(root, query, extended).await.unwrap();
            let full = run_as(root, &plain, extended).await.unwrap();
            assert_eq!(indexed, full, "{query}");
        }
    }
}
