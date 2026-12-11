//! A count, an integer sum, `row_number()`, `rank()` and `dense_rank()` are `BIGINT`, and they
//! still meet an `INTEGER` or `SMALLINT` value everywhere they used to: in `IN (subquery)`, `= ANY`
//! and `> ALL` over a subquery (either side), in a recursive query's recursive term, as the
//! ordering value of `percentile_cont`, as the epoch of `to_timestamp` and as the decimal places of
//! `round`. Views, materialized views, functions, procedures, triggers and row-level security
//! policies whose text compares them keep working.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, refused};

async fn tables(conn: &mut Conn) {
    for sql in [
        "CREATE TABLE t (id INT, g INT, si SMALLINT, bi BIGINT)",
        "INSERT INTO t VALUES (1, 1, 1, 1), (2, 1, 2, 2), (3, 2, 3, 3)",
        "CREATE TABLE p (i INT, s SMALLINT, b BIGINT, n NUMERIC(10, 2), f DOUBLE PRECISION)",
        "INSERT INTO p VALUES (1, 1, 1, 1, 1), (2, 2, 2, 2.5, 2), (3, 3, 3, 3, 3)",
    ] {
        ok(conn, sql).await;
    }
}

/// The values of a one-column result, in order.
async fn column(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_else(|| "NULL".to_owned()))
        .collect()
}

#[tokio::test]
async fn a_subquery_comparison_takes_an_integer_of_any_width() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    tables(root).await;
    // Each source returns one BIGINT column `c`: counts 2 and 1, sums 3 and 3, ranks 1 to 3.
    let sources = [
        ("SELECT count(*) AS c FROM t GROUP BY g", ["1", "2"]),
        ("SELECT sum(id) AS c FROM t GROUP BY g", ["3", "3"]),
        ("SELECT sum(si) AS c FROM t GROUP BY g", ["3", "3"]),
        (
            "SELECT row_number() OVER (ORDER BY id) AS c FROM t",
            ["1", "3"],
        ),
        ("SELECT rank() OVER (ORDER BY g) AS c FROM t", ["1", "3"]),
        (
            "SELECT dense_rank() OVER (ORDER BY g) AS c FROM t",
            ["1", "2"],
        ),
        ("SELECT bi AS c FROM t", ["1", "3"]),
    ];
    for (src, [low, high]) in sources {
        for col in ["i", "s", "b", "n"] {
            let hits = column(
                root,
                &format!("SELECT {col} FROM p WHERE {col} IN ({src}) ORDER BY 1"),
            )
            .await;
            if col != "n" {
                assert!(
                    hits.contains(&low.to_owned()) && hits.contains(&high.to_owned()),
                    "`{col} IN ({src})` gave {hits:?}"
                );
            }
            for shape in [
                format!("SELECT {col} FROM p WHERE {col} NOT IN ({src}) ORDER BY 1"),
                format!("SELECT {col} FROM p WHERE {col} = ANY ({src}) ORDER BY 1"),
                format!("SELECT {col} FROM p WHERE {col} >= ALL ({src}) ORDER BY 1"),
                format!("SELECT c FROM ({src}) s WHERE c IN (SELECT {col} FROM p) ORDER BY 1"),
                format!("SELECT c FROM ({src}) s WHERE c < ANY (SELECT {col} FROM p) ORDER BY 1"),
            ] {
                ok(root, &shape).await;
            }
        }
    }
    assert_eq!(
        column(
            root,
            "SELECT i FROM p WHERE i IN (SELECT count(*) FROM t GROUP BY g) ORDER BY 1"
        )
        .await,
        ["1", "2"]
    );
    assert_eq!(
        column(
            root,
            "SELECT i FROM p WHERE i NOT IN (SELECT count(*) FROM t GROUP BY g) ORDER BY 1"
        )
        .await,
        ["3"]
    );
    assert_eq!(
        column(
            root,
            "SELECT g FROM t GROUP BY g HAVING count(*) IN (SELECT s FROM p) ORDER BY 1"
        )
        .await,
        ["1", "2"]
    );
    assert_eq!(
        column(
            root,
            "SELECT i FROM p WHERE i > ALL (SELECT row_number() OVER () FROM t WHERE id < 3) \
             ORDER BY 1"
        )
        .await,
        ["3"]
    );
    // A NUMERIC probe meets an integer column by value, and a FLOAT one too.
    assert_eq!(
        column(
            root,
            "SELECT n FROM p WHERE n IN (SELECT bi FROM t) ORDER BY 1"
        )
        .await,
        ["1.00", "3.00"]
    );
    assert_eq!(
        column(
            root,
            "SELECT f FROM p WHERE f = ANY (SELECT count(*) FROM t GROUP BY g) ORDER BY 1"
        )
        .await,
        ["1", "2"]
    );
    // A date meets a timestamp subquery in their common type, as `=` does.
    assert_eq!(
        one(
            root,
            "SELECT DATE '2024-01-02' IN (SELECT TIMESTAMP '2024-01-02 00:00:00')"
        )
        .await,
        "true"
    );
    // The subquery's column is read in the common type too: a date meets a TIMESTAMPTZ probe as
    // the midnight of the session's time zone, so the answer follows the zone as `=` does.
    ok(root, "SET TIME ZONE '+07'").await;
    for (sql, expected) in [
        (
            "SELECT TIMESTAMPTZ '2024-01-02 00:00:00+07' IN (SELECT DATE '2024-01-02')",
            "true",
        ),
        (
            "SELECT TIMESTAMPTZ '2024-01-02 00:00:00+00' IN (SELECT DATE '2024-01-02')",
            "false",
        ),
        (
            "SELECT TIMESTAMPTZ '2024-01-02 00:00:00+07' = ANY (SELECT DATE '2024-01-02')",
            "true",
        ),
        (
            "SELECT TIMESTAMPTZ '2024-01-02 00:00:00+00' > ALL (SELECT DATE '2024-01-02')",
            "true",
        ),
        (
            "SELECT TIMESTAMP '2024-01-02 12:00:00' > ALL (SELECT DATE '2024-01-02')",
            "true",
        ),
        (
            "SELECT TIMESTAMP '2024-01-02 00:00:00' IN (SELECT DATE '2024-01-02')",
            "true",
        ),
    ] {
        assert_eq!(one(root, sql).await, expected, "{sql}");
    }
    ok(root, "SET TIME ZONE 'UTC'").await;
    // Types a comparison refuses are still refused.
    refused(root, "SELECT i FROM p WHERE i IN (SELECT 'x')", "42804").await;
    refused(
        root,
        "SELECT i FROM p WHERE i = ANY (SELECT DATE '2024-01-01')",
        "42804",
    )
    .await;
}

#[tokio::test]
async fn a_recursive_term_and_numeric_arguments_take_a_count() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    tables(root).await;
    // The recursive term's BIGINT feeds the INTEGER column the base term starts.
    assert_eq!(
        column(
            root,
            "WITH RECURSIVE r(x) AS (SELECT i FROM p WHERE i = 1 UNION ALL \
             SELECT x + (SELECT count(*) FROM t) FROM r WHERE x < 5) SELECT x FROM r ORDER BY 1"
        )
        .await,
        ["1", "4", "7"]
    );
    // Out of the base term's range is an error, as INTEGER arithmetic was.
    refused(
        root,
        "WITH RECURSIVE r(x) AS (SELECT i FROM p WHERE i = 1 UNION ALL \
         SELECT (SELECT count(*) FROM t) * 3000000000 FROM r WHERE x < 5) SELECT x FROM r",
        "22003",
    )
    .await;
    // A sum of SMALLINT values feeds a SMALLINT column as it did when it was a SMALLINT.
    assert_eq!(
        column(
            root,
            "WITH RECURSIVE r(x) AS (SELECT s FROM p WHERE i = 1 UNION ALL \
             SELECT x + (SELECT sum(si) FROM t) FROM r WHERE x < 5) SELECT x FROM r ORDER BY 1"
        )
        .await,
        ["1", "7"]
    );
    // An INTEGER or NUMERIC recursive term under a SMALLINT or INTEGER column is a mismatch, as
    // it always was.
    for sql in [
        "WITH RECURSIVE r(x) AS (SELECT s FROM p WHERE i = 1 UNION ALL \
         SELECT x + 1 FROM r WHERE x < 5) SELECT x FROM r",
        "WITH RECURSIVE r(x) AS (SELECT i FROM p WHERE i = 1 UNION ALL \
         SELECT x + 1.5 FROM r WHERE x < 5) SELECT x FROM r",
    ] {
        refused(root, sql, "42804").await;
    }
    assert_eq!(
        one(
            root,
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY c) \
             FROM (SELECT count(*) AS c FROM t GROUP BY g) s"
        )
        .await,
        "1.5"
    );
    assert_eq!(
        one(
            root,
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY bi) FROM t"
        )
        .await,
        "2"
    );
    assert_eq!(
        one(
            root,
            "SELECT to_timestamp(count(*)) = TIMESTAMPTZ '1970-01-01 00:00:03+00' FROM t"
        )
        .await,
        "true"
    );
    assert_eq!(
        one(root, "SELECT width_bucket(count(*), 0, 10, 5) FROM t").await,
        "2"
    );
    assert_eq!(
        one(root, "SELECT round(1.23456, count(*)) FROM t").await,
        "1.235"
    );
}

#[tokio::test]
async fn stored_objects_comparing_a_count_with_an_integer_keep_working() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    tables(root).await;
    for sql in [
        "CREATE VIEW vin AS SELECT id FROM t WHERE id IN (SELECT count(*) FROM t)",
        "CREATE VIEW vrn AS SELECT id FROM t WHERE id IN (SELECT row_number() OVER () FROM t)",
        "CREATE VIEW vhav AS SELECT g, count(*) AS n FROM t GROUP BY g \
         HAVING count(*) IN (SELECT id FROM t)",
        "CREATE MATERIALIZED VIEW mvin AS SELECT id FROM t \
         WHERE id = ANY (SELECT count(*) FROM t GROUP BY g)",
        "CREATE FUNCTION fin(x INT) RETURNS BOOLEAN LANGUAGE plpgsql AS \
         'BEGIN RETURN x IN (SELECT count(*) FROM t); END'",
        "CREATE FUNCTION fsql(x SMALLINT) RETURNS BOOLEAN AS 'SELECT x IN (SELECT sum(si) FROM t)'",
        "CREATE TABLE seen (x INT)",
        "CREATE PROCEDURE pin(x INT) AS \
         'BEGIN IF x IN (SELECT count(*) FROM t) THEN INSERT INTO seen VALUES (x); END IF; END'",
        "CREATE TABLE trg (a INT)",
        "CREATE FUNCTION trgf() RETURNS TRIGGER LANGUAGE plpgsql AS \
         'BEGIN IF NEW.a IN (SELECT count(*) FROM t) THEN NEW.a := NEW.a + 100; END IF; RETURN NEW; END'",
        "CREATE TRIGGER trgt BEFORE INSERT ON trg FOR EACH ROW EXECUTE FUNCTION trgf()",
        "CREATE TABLE pol (id INT)",
        "INSERT INTO pol VALUES (1), (2), (3)",
        "ALTER TABLE pol ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON pol USING (id IN (SELECT count(*) FROM t))",
        "GRANT SELECT ON pol, t TO alice",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(column(root, "SELECT * FROM vin").await, ["3"]);
    assert_eq!(
        column(root, "SELECT * FROM vrn ORDER BY 1").await,
        ["1", "2", "3"]
    );
    assert_eq!(
        column(root, "SELECT g FROM vhav ORDER BY 1").await,
        ["1", "2"]
    );
    ok(root, "REFRESH MATERIALIZED VIEW mvin").await;
    assert_eq!(
        column(root, "SELECT * FROM mvin ORDER BY 1").await,
        ["1", "2"]
    );
    assert_eq!(one(root, "SELECT fin(3)").await, "true");
    assert_eq!(one(root, "SELECT fsql(CAST(6 AS SMALLINT))").await, "true");
    ok(root, "CALL pin(3)").await;
    assert_eq!(column(root, "SELECT x FROM seen").await, ["3"]);
    ok(root, "INSERT INTO trg VALUES (3), (4)").await;
    assert_eq!(
        column(root, "SELECT a FROM trg ORDER BY 1").await,
        ["4", "103"]
    );
    assert_eq!(column(&mut db.alice, "SELECT id FROM pol").await, ["3"]);
    assert_eq!(
        column(
            root,
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name IN ('vin', 'vrn', 'vhav') ORDER BY table_name, ordinal_position"
        )
        .await,
        ["g", "n", "id", "id"]
    );
}
