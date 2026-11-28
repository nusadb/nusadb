//! `GROUP BY` takes an output column's name, as the reference reads it: a column of the `FROM`
//! clause of that name wins, a name inside an expression is never an output column, and two output
//! columns of one name with different expressions are ambiguous. `DISTINCT ON` reads an output
//! column's name first, as `ORDER BY` does. `HAVING` and `WHERE` read only the `FROM` clause.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, run_as};

async fn setup(root: &mut Conn) {
    ok(root, "CREATE TABLE t (score INT, name TEXT, x INT)").await;
    ok(
        root,
        "INSERT INTO t VALUES (12, 'a', 1), (25, 'b', 2), (37, 'a', 1), (49, 'c', 3), (12, 'b', 2)",
    )
    .await;
}

/// The rows of `sql` as `a,b|c,d`, or the SQLSTATE it is refused with.
async fn answer(conn: &mut Conn, sql: &str, extended: bool) -> String {
    match run_as(conn, sql, extended).await {
        Ok(rows) => rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| v.as_deref().unwrap_or("NULL"))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("|"),
        Err(code) => format!("ERR {code}"),
    }
}

#[tokio::test]
async fn group_by_takes_an_output_column_name() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        for (sql, want) in [
            (
                "SELECT width_bucket(score, 10, 50, 10) AS b, count(*) FROM t GROUP BY b ORDER BY b",
                "1,2|4,1|7,1|10,1",
            ),
            (
                "SELECT score / 10 AS bucket, count(*) FROM t GROUP BY bucket ORDER BY 1",
                "1,2|2,1|3,1|4,1",
            ),
            (
                "SELECT name AS n, count(*) FROM t GROUP BY n ORDER BY n",
                "a,2|b,2|c,1",
            ),
            (
                "SELECT name AS \"G\", count(*) FROM t GROUP BY \"G\" ORDER BY 1",
                "a,2|b,2|c,1",
            ),
            (
                "SELECT name AS g, count(*) FROM t GROUP BY (g) ORDER BY 1",
                "a,2|b,2|c,1",
            ),
            // Mixed with a position, and with the column it names.
            (
                "SELECT name AS g, score % 2 AS h, count(*) FROM t GROUP BY 1, h ORDER BY 1, 2",
                "a,0,1|a,1,1|b,0,1|b,1,1|c,1,1",
            ),
            (
                "SELECT name AS g, sum(score) FROM t GROUP BY g, name ORDER BY 1",
                "a,49|b,37|c,49",
            ),
            // An expression over the column a name reports: `lower(name)` reports `lower`.
            (
                "SELECT lower(name), count(*) FROM t GROUP BY lower ORDER BY 1",
                "a,2|b,2|c,1",
            ),
            // The same expression under one name twice is not ambiguous.
            (
                "SELECT name AS g, name AS g FROM t GROUP BY g ORDER BY 1",
                "a,a|b,b|c,c",
            ),
            // HAVING reads the FROM clause and aggregates, as before.
            (
                "SELECT name AS g, count(*) FROM t GROUP BY g HAVING count(*) > 1 ORDER BY 1",
                "a,2|b,2",
            ),
            (
                "SELECT name AS g, count(*) FROM t GROUP BY g HAVING name <> 'a' ORDER BY 1",
                "b,2|c,1",
            ),
            // A subquery reading the grouped column.
            (
                "SELECT name AS g, (SELECT count(*) FROM t t2 WHERE t2.name = t.name) FROM t \
                 GROUP BY g ORDER BY 1",
                "a,2|b,2|c,1",
            ),
        ] {
            assert_eq!(answer(root, sql, extended).await, want, "`{sql}`");
        }
    }
}

#[tokio::test]
async fn grouping_sets_rollup_and_cube_take_output_column_names() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (sql, want) in [
        (
            "SELECT name AS g, count(*) FROM t GROUP BY ROLLUP (g) ORDER BY 1",
            "a,2|b,2|c,1|NULL,5",
        ),
        (
            "SELECT name AS g, x AS y, count(*) FROM t GROUP BY GROUPING SETS ((g), (y)) ORDER \
             BY 1, 2",
            "a,NULL,2|b,NULL,2|c,NULL,1|NULL,1,2|NULL,2,2|NULL,3,1",
        ),
        (
            "SELECT name AS g, x AS y, count(*) FROM t GROUP BY GROUPING SETS ((g), y, ()) ORDER \
             BY 1, 2",
            "a,NULL,2|b,NULL,2|c,NULL,1|NULL,1,2|NULL,2,2|NULL,3,1|NULL,NULL,5",
        ),
        (
            "SELECT name AS g, x AS y, count(*) FROM t GROUP BY CUBE (g, y) ORDER BY 1, 2",
            "a,1,2|a,NULL,2|b,2,2|b,NULL,2|c,3,1|c,NULL,1|NULL,1,2|NULL,2,2|NULL,3,1|NULL,NULL,5",
        ),
    ] {
        assert_eq!(answer(root, sql, false).await, want, "`{sql}`");
    }
}

#[tokio::test]
async fn a_from_column_wins_and_other_names_stay_refused() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        for (sql, code) in [
            // `score` is a column of `t`, so it groups by `t.score` and `x` is not grouped.
            ("SELECT x AS score, count(*) FROM t GROUP BY score", "42803"),
            ("SELECT x AS name, count(*) FROM t GROUP BY name", "42803"),
            // A name inside an expression is not an output column.
            (
                "SELECT score + 1 AS b, count(*) FROM t GROUP BY b + 1",
                "42703",
            ),
            ("SELECT t.name AS g, count(*) FROM t GROUP BY t.g", "42703"),
            // Two output columns of the name, with different expressions.
            ("SELECT score AS a, x AS a FROM t GROUP BY a", "42702"),
            ("SELECT score AS s, name AS s FROM t GROUP BY s", "42702"),
            // An aggregate cannot be a grouping key.
            ("SELECT count(*) AS c FROM t GROUP BY c", "42803"),
            // HAVING and WHERE do not read output column names.
            (
                "SELECT name AS g, count(*) FROM t GROUP BY g HAVING g <> 'a'",
                "42703",
            ),
            ("SELECT name AS g FROM t WHERE g = 'a' GROUP BY g", "42703"),
            ("SELECT name AS g, count(*) FROM t GROUP BY nosuch", "42703"),
        ] {
            assert_eq!(
                answer(root, sql, extended).await,
                format!("ERR {code}"),
                "`{sql}` (extended: {extended})"
            );
        }
    }
}

#[tokio::test]
async fn distinct_on_reads_an_output_column_name_first() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (sql, want) in [
        (
            "SELECT DISTINCT ON (g) name AS g, score FROM t ORDER BY g, score",
            "a,12|b,12|c,49",
        ),
        // An output column shadows the FROM column of the same name, as in ORDER BY.
        (
            "SELECT DISTINCT ON (score) x AS score, name FROM t ORDER BY score, name",
            "1,a|2,b|3,c",
        ),
        (
            "SELECT DISTINCT ON (name) name, score FROM t ORDER BY name, score DESC",
            "a,37|b,25|c,49",
        ),
    ] {
        assert_eq!(answer(root, sql, false).await, want, "`{sql}`");
    }
}
