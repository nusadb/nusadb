//! A `WHERE` conjunct over the two inputs of an inner or cross join is the join's own predicate:
//! the pairs it rejects are never built, instead of the whole product being built and filtered
//! above the join. A conjunct a later RIGHT or FULL join would null-extend stays above, as does one
//! carrying a subquery, so every result is what it was.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one};

/// The plan `EXPLAIN` prints for `sql`, one operator per line, indentation removed.
async fn plan(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, &format!("EXPLAIN {sql}"))
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_default().trim().to_owned())
        .collect()
}

#[tokio::test]
async fn a_where_over_both_inputs_runs_inside_an_inner_join() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE a (x INT)",
        "CREATE TABLE b (x INT)",
        "CREATE TABLE c (x INT)",
        "INSERT INTO a VALUES (1), (2), (3)",
        "INSERT INTO b VALUES (2), (3), (4)",
        "INSERT INTO c VALUES (3), (9)",
    ] {
        ok(root, sql).await;
    }
    // A comma join and a CROSS JOIN with a predicate over both sides: an inner join carrying it,
    // and no Filter above.
    for sql in [
        "SELECT count(*) FROM a, b WHERE a.x + b.x = 5",
        "SELECT count(*) FROM a CROSS JOIN b WHERE a.x + b.x = 5",
        "SELECT count(*) FROM a JOIN b ON true WHERE a.x + b.x = 5",
    ] {
        assert_eq!(one(root, sql).await, "3", "{sql}");
        let lines = plan(root, sql).await;
        assert!(
            lines.iter().any(|l| l == "NestedLoopJoin (Inner)"),
            "{sql}: {lines:?}"
        );
        assert!(!lines.iter().any(|l| l == "Filter"), "{sql}: {lines:?}");
    }
    // An equality over both sides makes the join a hash join.
    let sql = "SELECT count(*) FROM a, b WHERE a.x = b.x";
    assert_eq!(one(root, sql).await, "2");
    let lines = plan(root, sql).await;
    assert!(
        lines.iter().any(|l| l.starts_with("HashJoin (Inner")),
        "{lines:?}"
    );
    // A conjunct over the first two inputs runs inside their join; one over all three above.
    let sql = "SELECT count(*) FROM a, b, c WHERE a.x < b.x AND a.x + b.x + c.x = 8";
    assert_eq!(one(root, sql).await, "2");
    let lines = plan(root, sql).await;
    assert_eq!(
        lines
            .iter()
            .filter(|l| *l == "NestedLoopJoin (Inner)")
            .count(),
        2,
        "{lines:?}"
    );
    // A later RIGHT JOIN null-extends the rows the conjunct would remove: it stays above, and the
    // unmatched right rows are still not kept.
    let sql = "SELECT count(*) FROM a CROSS JOIN b RIGHT JOIN c ON b.x = c.x WHERE a.x + b.x = 5";
    assert_eq!(one(root, sql).await, "1");
    let lines = plan(root, sql).await;
    assert!(lines.iter().any(|l| l == "Filter"), "{lines:?}");
    // The same conjunct with a subquery stays above too, and holds.
    let sql = "SELECT count(*) FROM a, b WHERE a.x + b.x = (SELECT min(x) + 2 FROM c)";
    assert_eq!(one(root, sql).await, "3");
    // Over larger inputs the pairs rejected are never kept: the count over nine million pairs
    // comes back, and a pair that does match is found.
    ok(root, "CREATE TABLE big (v INT)").await;
    ok(
        root,
        "INSERT INTO big SELECT g FROM generate_series(1, 3000) AS g",
    )
    .await;
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM big p, big q WHERE p.v + q.v = -1"
        )
        .await,
        "0"
    );
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM big p, big q WHERE p.v + q.v = 6000"
        )
        .await,
        "1"
    );
}
