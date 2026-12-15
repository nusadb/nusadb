//! What an `UPDATE` or `DELETE` over a partitioned table or an inheritance parent reads besides its
//! target rows. The parent and its descendants are written one after another, and a statement sees
//! its own writes, so an uncorrelated subquery and a `FROM` / `USING` source are read once, before
//! the first write, and a correlated subquery is refused.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts by panicking on failure"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, run_as};

/// A partitioned table `p` holding (1, 1) and (11, 5) in two partitions.
const PARTITIONED: &[&str] = &[
    "CREATE TABLE p (id INT, x INT) PARTITION BY RANGE (id)",
    "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
    "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20)",
    "INSERT INTO p VALUES (1, 1), (11, 5)",
];

/// An inheritance parent `p` holding (1, 1), with (11, 5) in its child `p2`.
const INHERITED: &[&str] = &[
    "CREATE TABLE p (id INT, x INT)",
    "CREATE TABLE p2 (more INT) INHERITS (p)",
    "INSERT INTO p VALUES (1, 1)",
    "INSERT INTO p2 VALUES (11, 5, 0)",
];

/// The rows read through `p`, as `id,x|id,x`.
async fn rows_of_p(conn: &mut Conn) -> String {
    ok(conn, "SELECT id, x FROM p ORDER BY id")
        .await
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| v.as_deref().unwrap_or("NULL"))
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// A database set up with `setup`, checked to hold both rows through the parent.
async fn database(setup: &[&str]) -> Db {
    let mut db = Db::new().await;
    for sql in setup {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(rows_of_p(&mut db.root).await, "1,1|11,5");
    db
}

#[tokio::test]
async fn a_write_over_a_parent_reads_the_tables_as_they_were_before_it() {
    for setup in [PARTITIONED, INHERITED] {
        for (sql, want) in [
            (
                "UPDATE p SET x = x + (SELECT sum(o.x) FROM p o)",
                "1,7|11,11",
            ),
            (
                "UPDATE p SET x = 9 WHERE x IN (SELECT o.x FROM p o WHERE o.x < 6)",
                "1,9|11,9",
            ),
            (
                "UPDATE p SET x = 0 WHERE 1 = ANY (SELECT o.x FROM p o)",
                "1,0|11,0",
            ),
            (
                "UPDATE p SET x = p.x + s.x FROM p s WHERE s.id = 1",
                "1,2|11,6",
            ),
            (
                "UPDATE p SET x = p.x + s.n FROM (SELECT sum(x) AS n FROM p) s",
                "1,7|11,11",
            ),
            (
                "DELETE FROM p WHERE EXISTS (SELECT 1 FROM p o WHERE o.id = 1)",
                "",
            ),
            ("DELETE FROM p USING p s WHERE s.id = 1 AND s.x <= p.x", ""),
            (
                "DELETE FROM p WHERE x >= (SELECT min(o.x) FROM p o) AND 2 = (SELECT count(*) FROM p)",
                "",
            ),
        ] {
            for extended in [false, true] {
                let mut db = database(setup).await;
                run_as(&mut db.root, sql, extended)
                    .await
                    .unwrap_or_else(|code| panic!("`{sql}` was refused with {code}"));
                assert_eq!(
                    rows_of_p(&mut db.root).await,
                    want,
                    "`{sql}` after `{}` (extended: {extended})",
                    setup.first().expect("a setup has statements"),
                );
            }
        }
    }
}

#[tokio::test]
async fn a_correlated_subquery_in_a_write_over_a_parent_is_refused() {
    for setup in [PARTITIONED, INHERITED] {
        let mut db = database(setup).await;
        let root = &mut db.root;
        for sql in [
            "UPDATE p SET x = (SELECT sum(o.x) FROM p o WHERE o.id <= p.id)",
            "DELETE FROM p WHERE EXISTS (SELECT 1 FROM p o WHERE o.id <> p.id)",
        ] {
            for extended in [false, true] {
                assert_eq!(
                    run_as(root, sql, extended).await,
                    Err("0A000".to_owned()),
                    "`{sql}` (extended: {extended})"
                );
                assert_eq!(rows_of_p(root).await, "1,1|11,5", "`{sql}` wrote a row");
            }
        }
        // One table below the parent, named on its own, is one table, and its subquery may read
        // the whole tree.
        ok(
            root,
            "UPDATE p2 SET x = (SELECT sum(o.x) FROM p o WHERE o.id <= p2.id)",
        )
        .await;
        assert_eq!(rows_of_p(root).await, "1,1|11,6");
    }
}
