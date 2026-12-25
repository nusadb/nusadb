//! A correlated subquery is planned again for each outer row with that row's values in its
//! `WHERE`, so a comparison of an indexed column with an outer column looks the rows up through
//! the index instead of reading the whole table for every outer row. `EXPLAIN` shows the plan of
//! each subquery under the operator that evaluates it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, run_as};

/// The rows of `sql`, each as its cells joined with `|`.
async fn lines(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|c| c.unwrap_or_else(|| "NULL".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

/// `orders` with an index on `cid`, the same rows in `plain` with no index, and `customers`.
async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE TABLE customers (id INT PRIMARY KEY, region INT, big BIGINT)",
        "INSERT INTO customers SELECT g, g % 7, g FROM generate_series(1, 300) g",
        "INSERT INTO customers VALUES (301, NULL, NULL)",
        "CREATE TABLE orders (id INT PRIMARY KEY, cid INT, amt INT)",
        "INSERT INTO orders SELECT g, g % 300 + 1, g FROM generate_series(1, 3000) g",
        "INSERT INTO orders VALUES (3001, NULL, 5)",
        "CREATE INDEX orders_cid ON orders (cid)",
        "CREATE TABLE plain (id INT PRIMARY KEY, cid INT, amt INT)",
        "INSERT INTO plain SELECT id, cid, amt FROM orders",
        "ANALYZE",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn a_correlated_subquery_reads_through_an_index() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    let plan = lines(
        root,
        "EXPLAIN SELECT c.id, (SELECT max(o.amt) FROM orders o WHERE o.cid = c.id) FROM customers c",
    )
    .await;
    let sub = plan
        .iter()
        .position(|l| l.trim() == "SubPlan (for each outer row)")
        .unwrap_or_else(|| panic!("no correlated subplan in {plan:?}"));
    assert!(
        plan[sub..]
            .iter()
            .any(|l| l.contains("IndexScan: orders using orders_cid")),
        "{plan:?}"
    );
    // An uncorrelated subquery runs once.
    let plan = lines(
        root,
        "EXPLAIN SELECT id FROM customers WHERE id IN (SELECT cid FROM orders WHERE amt < 3)",
    )
    .await;
    assert!(
        plan.iter().any(|l| l.trim() == "SubPlan (once)"),
        "{plan:?}"
    );
}

#[tokio::test]
async fn the_index_lookup_returns_what_a_full_read_returns() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    // Each query against `orders` (indexed) and `plain` (not) must agree, over both protocols.
    let queries = [
        "SELECT c.id, (SELECT max(o.amt) FROM T o WHERE o.cid = c.id) FROM customers c ORDER BY 1",
        "SELECT c.id, (SELECT count(*) FROM T o WHERE c.id = o.cid AND o.amt > 1500) FROM customers c \
         ORDER BY 1",
        "SELECT c.id FROM customers c WHERE EXISTS (SELECT 1 FROM T o WHERE o.cid = c.id AND o.amt \
         > 2990) ORDER BY 1",
        "SELECT c.id FROM customers c WHERE NOT EXISTS (SELECT 1 FROM T o WHERE o.cid = c.region) \
         ORDER BY 1",
        "SELECT c.id, (SELECT count(*) FROM T o WHERE o.cid = c.big) FROM customers c ORDER BY 1",
        "SELECT c.id, (SELECT count(*) FROM T o WHERE o.cid BETWEEN c.id AND c.id + 1) FROM \
         customers c ORDER BY 1",
        "SELECT c.id, (SELECT count(*) FROM T o WHERE o.cid < c.region) FROM customers c ORDER BY 1",
        "SELECT c.id, (SELECT count(*) FROM T o WHERE o.cid IN (c.id, c.region)) FROM customers c \
         ORDER BY 1",
        "SELECT c.id, (SELECT min(o.id) FROM T o WHERE o.cid = c.id AND EXISTS (SELECT 1 FROM \
         customers p WHERE p.id = o.cid AND p.region = c.region)) FROM customers c WHERE c.id < 40 \
         ORDER BY 1",
    ];
    for query in queries {
        for extended in [false, true] {
            let indexed = run_as(root, &query.replace(" T ", " orders "), extended)
                .await
                .unwrap();
            let full = run_as(root, &query.replace(" T ", " plain "), extended)
                .await
                .unwrap();
            assert_eq!(indexed, full, "{query}");
            assert!(!indexed.is_empty(), "{query}");
        }
    }
}
