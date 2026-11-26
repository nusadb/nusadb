//! A nested-loop join hands each joined row on as it makes it: what it holds is its inner input,
//! never the product, so a count, a filter or a limit over the cross join of two inputs runs in the
//! memory of one of them. Every join kind keeps its rows, its NULL-padded unmatched rows and their
//! order.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, run_as};

/// A product far larger than the work memory set for the session is counted, filtered and limited
/// without holding it: before, the join collected every joined row and refused past the budget.
#[tokio::test]
async fn a_cross_join_is_counted_without_holding_the_product() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE a (x INT)").await;
    ok(
        root,
        "INSERT INTO a SELECT g FROM generate_series(1, 2000) AS g",
    )
    .await;
    ok(root, "CREATE TABLE b (y INT)").await;
    ok(
        root,
        "INSERT INTO b SELECT g FROM generate_series(1, 2000) AS g",
    )
    .await;
    ok(root, "SET work_mem = '1MB'").await;
    for extended in [false, true] {
        for (sql, want) in [
            ("SELECT count(*) FROM a, b", "4000000"),
            (
                "SELECT count(*) FROM a CROSS JOIN b WHERE a.x + b.y = 3",
                "2",
            ),
            (
                "SELECT count(*) FROM a, b WHERE a.x + b.y = 3 OR EXISTS (SELECT 1 WHERE false)",
                "2",
            ),
            (
                "SELECT count(*) FROM a LEFT JOIN b ON a.x + b.y = 3",
                "2000",
            ),
            ("SELECT count(*) FROM (SELECT a.x FROM a, b LIMIT 5) s", "5"),
            (
                "SELECT count(*) FROM generate_series(1, 2000) AS g, generate_series(1, 2000) AS h",
                "4000000",
            ),
        ] {
            let rows = run_as(root, sql, extended)
                .await
                .unwrap_or_else(|code| panic!("`{sql}` refused with {code}"));
            assert_eq!(rows[0][0].as_deref(), Some(want), "{sql}");
        }
    }
}

/// Every join kind a nested loop runs gives the rows, the NULL-padded unmatched rows on either side
/// and the order it gave when it collected both inputs.
#[tokio::test]
async fn every_nested_loop_join_kind_keeps_its_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE l (k INT, v TEXT)").await;
    ok(root, "INSERT INTO l VALUES (1, 'a'), (2, 'b'), (3, 'c')").await;
    ok(root, "CREATE TABLE r (k INT, w TEXT)").await;
    ok(root, "INSERT INTO r VALUES (2, 'x'), (3, 'y'), (4, 'z')").await;
    // A predicate no hash join can take: the join runs as a nested loop.
    for (kind, want) in [
        ("JOIN", "2:b:2:x|3:c:3:y"),
        ("LEFT JOIN", "1:a::|2:b:2:x|3:c:3:y"),
        ("RIGHT JOIN", "2:b:2:x|3:c:3:y|::4:z"),
        ("FULL JOIN", "1:a::|2:b:2:x|3:c:3:y|::4:z"),
    ] {
        let rows = ok(
            root,
            &format!(
                "SELECT l.k, l.v, r.k, r.w FROM l {kind} r ON l.k + 0 >= r.k AND l.k <= r.k \
                 ORDER BY l.k NULLS LAST, r.k"
            ),
        )
        .await;
        let got = rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| cell.clone().unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join(":")
            })
            .collect::<Vec<_>>()
            .join("|");
        assert_eq!(got, want, "{kind}");
    }
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM l FULL JOIN r ON l.k + r.k > 100"
        )
        .await,
        "6"
    );
}

/// A streamed `LEFT JOIN LATERAL` keeps every left row its right side finds nothing for, padded
/// with NULLs, as the materializing join does.
#[tokio::test]
async fn a_streamed_left_lateral_join_keeps_its_unmatched_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE l (k INT, v TEXT)").await;
    ok(
        root,
        "INSERT INTO l VALUES (1, 'a'), (2, 'b'), (3, 'c'), (5, 'e')",
    )
    .await;
    ok(root, "CREATE TABLE r (k INT, w TEXT)").await;
    ok(
        root,
        "INSERT INTO r VALUES (2, 'x'), (3, 'y'), (3, 'yy'), (4, 'z')",
    )
    .await;
    // The count pulls the join row by row: no sort or limit collects it first.
    let counts = ok(
        root,
        "SELECT count(*), count(x.w), count(*) FILTER (WHERE x.w IS NULL) \
         FROM l LEFT JOIN LATERAL (SELECT r.w FROM r WHERE r.k = l.k) x ON true",
    )
    .await;
    assert_eq!(
        counts,
        vec![vec![
            Some("5".to_owned()),
            Some("3".to_owned()),
            Some("2".to_owned())
        ]]
    );
    let inner = one(
        root,
        "SELECT count(*) FROM l JOIN LATERAL (SELECT r.w FROM r WHERE r.k = l.k) x ON true",
    )
    .await;
    assert_eq!(inner, "3");
}

/// A `UNION ALL` passes its branches' rows on as they are made: a count over a `UNION ALL` of a
/// product far larger than the session's work memory is answered, branches keep their order, and a
/// CTE computed once that both branches read is read by each.
#[tokio::test]
async fn a_union_all_is_counted_without_holding_its_branches() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE a (x INT)").await;
    ok(
        root,
        "INSERT INTO a SELECT g FROM generate_series(1, 2000) AS g",
    )
    .await;
    ok(root, "SET work_mem = '1MB'").await;
    for (sql, want) in [
        (
            "SELECT count(*) FROM (SELECT p.x FROM a AS p, a AS q UNION ALL SELECT 1) AS u",
            "4000001",
        ),
        (
            "SELECT count(*) FROM (SELECT p.x FROM a AS p, a AS q WHERE p.x = q.x \
             UNION ALL SELECT x FROM a UNION ALL SELECT x FROM a WHERE x < 10) AS u",
            "4009",
        ),
        (
            "SELECT string_agg(v::text, ',') FROM (SELECT 1 AS v UNION ALL SELECT 2 \
             UNION ALL SELECT 3) AS u",
            "1,2,3",
        ),
        (
            "WITH c AS (SELECT x FROM a WHERE x <= 3) SELECT count(*) || ',' || sum(x) \
             FROM (SELECT x FROM c UNION ALL SELECT x * 10 FROM c) AS u",
            "6,66",
        ),
    ] {
        assert_eq!(one(root, sql).await, want, "{sql}");
    }
}

/// A function in `FROM` that reads no earlier item and calls nothing volatile gives the same rows
/// for every left row, so an equality join over two of them is a hash join; one that reads the
/// left row, or calls a volatile function, still runs again for each left row.
#[tokio::test(flavor = "multi_thread")]
async fn an_uncorrelated_function_in_from_joins_like_a_table() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    let plan = ok(
        root,
        "EXPLAIN SELECT count(*) FROM generate_series(1, 300000) a \
         JOIN generate_series(1, 300000) b ON a = b",
    )
    .await
    .into_iter()
    .flatten()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n");
    assert!(plan.contains("HashJoin"), "{plan}");
    assert!(!plan.contains("LateralJoin"), "{plan}");
    let joined = one(
        root,
        "SELECT count(*) FROM generate_series(1, 300000) a \
         JOIN generate_series(1, 300000) b ON a = b",
    )
    .await;
    assert_eq!(joined, "300000");
    let left = ok(
        root,
        "SELECT a, b FROM generate_series(1, 3) a \
         LEFT JOIN generate_series(2, 5) b ON a = b ORDER BY a",
    )
    .await;
    assert_eq!(
        left,
        vec![
            vec![Some("1".to_owned()), None],
            vec![Some("2".to_owned()), Some("2".to_owned())],
            vec![Some("3".to_owned()), Some("3".to_owned())],
        ]
    );
    // Reading the left row: a series per left row.
    let correlated = one(
        root,
        "SELECT count(*) FROM generate_series(1, 4) a, generate_series(1, a) b",
    )
    .await;
    assert_eq!(correlated, "10");
    let plan = ok(
        root,
        "EXPLAIN SELECT count(*) FROM generate_series(1, 4) a, generate_series(1, a) b",
    )
    .await
    .into_iter()
    .flatten()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n");
    assert!(plan.contains("LateralJoin"), "{plan}");
    // A volatile call: one value per left row.
    let volatile = one(
        root,
        "SELECT count(DISTINCT r) FROM generate_series(1, 50) a, LATERAL (SELECT random() AS r) s",
    )
    .await;
    assert_eq!(volatile, "50");
    // A routine of the session's may change what it returns, or change something: it runs again
    // for each left row too.
    for sql in [
        "CREATE TABLE calls (n INT)",
        "CREATE FUNCTION counted() RETURNS INT LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO calls VALUES (1); RETURN 7; END $$",
    ] {
        ok(root, sql).await;
    }
    let routine = one(
        root,
        "SELECT sum(s.c) FROM generate_series(1, 5) a, LATERAL (SELECT counted() AS c) s",
    )
    .await;
    assert_eq!(routine, "35");
    assert_eq!(one(root, "SELECT count(*) FROM calls").await, "5");
    // A routine in the WHERE of an input that reads no left row filters its rows once, like the
    // filter of a table: once per row of the input, not again for every left row.
    ok(root, "DELETE FROM calls").await;
    ok(root, "CREATE TABLE four (id INT)").await;
    ok(root, "INSERT INTO four VALUES (1), (2), (3), (4)").await;
    ok(
        root,
        "CREATE FUNCTION passes() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO calls VALUES (1); RETURN true; END $$",
    )
    .await;
    let filtered = one(
        root,
        "SELECT count(*) FROM generate_series(1, 3) a, LATERAL (SELECT id FROM four WHERE passes()) s",
    )
    .await;
    assert_eq!(filtered, "12");
    assert_eq!(one(root, "SELECT count(*) FROM calls").await, "4");
    // A built-in whose value changes per call, in the WHERE of an input that reads no left row,
    // runs again for each left row: each left row meets rows of its own.
    let counts = ok(
        root,
        "SELECT count(*) FROM generate_series(1, 20) a, LATERAL (SELECT id FROM \
         generate_series(1, 200) id WHERE random() < 0.5) s GROUP BY a",
    )
    .await
    .into_iter()
    .flatten()
    .flatten()
    .collect::<std::collections::HashSet<_>>();
    assert!(counts.len() > 1, "{counts:?}");
}
