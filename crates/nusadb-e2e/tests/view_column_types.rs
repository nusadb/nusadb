//! The columns of a view, in `information_schema.columns` and `SHOW COLUMNS`, carry the type of
//! the value the view returns: a count, a sum of integers, a row number and a rank are `BIGINT`, a
//! `SMALLINT` stays one, and a cast names the type it casts to with its length or precision.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok};

/// The rows of `sql`, each row's cells joined with `|` (`NULL` as `-`).
async fn lines(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.clone().unwrap_or_else(|| "-".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

async fn setup(conn: &mut Conn) {
    for sql in [
        "CREATE TABLE src (i INT, s SMALLINT, b BIGINT, n NUMERIC(10, 2), v VARCHAR(5), \
         f DOUBLE PRECISION)",
        "INSERT INTO src VALUES (2000000000, 1, 1, 1.5, 'ab', 0.5), \
         (2000000000, 2, 2, 2.5, 'cd', 1.5)",
        "CREATE VIEW totals AS SELECT count(*) AS c, sum(i) AS si, sum(s) AS ss, max(s) AS ms, \
         avg(i) AS ai FROM src",
        "CREATE VIEW ranked AS SELECT row_number() OVER () AS rn, rank() OVER (ORDER BY i) AS rk, \
         s, s + s AS twice, i + b AS ib, CAST(i AS BIGINT) AS cb, 3000000000 AS big FROM src",
        "CREATE VIEW cast_to AS SELECT CAST(f AS NUMERIC(8, 3)) AS n83, n, n * 2 AS n2, \
         CAST(v AS VARCHAR(3)) AS v3, v, CAST(f AS REAL) AS r, upper(v) AS up FROM src",
    ] {
        ok(conn, sql).await;
    }
}

const COLUMNS: &str = "SELECT table_name, column_name, data_type, character_maximum_length, \
                       numeric_precision, numeric_scale \
                       FROM information_schema.columns \
                       WHERE table_name IN ('totals', 'ranked', 'cast_to') \
                       ORDER BY table_name, ordinal_position";

#[tokio::test]
async fn view_columns_carry_the_type_of_their_value() {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    assert_eq!(
        lines(&mut db.root, COLUMNS).await,
        [
            "cast_to|n83|numeric|-|8|3",
            "cast_to|n|numeric|-|10|2",
            "cast_to|n2|numeric|-|-|-",
            "cast_to|v3|character varying|3|-|-",
            "cast_to|v|character varying|5|-|-",
            "cast_to|r|real|-|-|-",
            "cast_to|up|text|-|-|-",
            "ranked|rn|bigint|-|-|-",
            "ranked|rk|bigint|-|-|-",
            "ranked|s|smallint|-|-|-",
            "ranked|twice|smallint|-|-|-",
            "ranked|ib|bigint|-|-|-",
            "ranked|cb|bigint|-|-|-",
            "ranked|big|bigint|-|-|-",
            "totals|c|bigint|-|-|-",
            "totals|si|bigint|-|-|-",
            "totals|ss|bigint|-|-|-",
            "totals|ms|smallint|-|-|-",
            "totals|ai|numeric|-|-|-",
        ]
    );
    // The view returns what its columns say.
    assert_eq!(
        lines(&mut db.root, "SELECT c, si FROM totals").await,
        ["2|4000000000"]
    );
    assert_eq!(
        lines(&mut db.root, "SHOW COLUMNS FROM cast_to").await,
        [
            "n83|NUMERIC(8,3)|true",
            "n|NUMERIC(10,2)|true",
            "n2|NUMERIC|true",
            "v3|VARCHAR(3)|true",
            "v|VARCHAR(5)|true",
            "r|REAL|true",
            "up|TEXT|true",
        ]
    );
    assert_eq!(
        lines(&mut db.root, "SHOW COLUMNS FROM totals").await,
        [
            "c|BIGINT|true",
            "si|BIGINT|true",
            "ss|BIGINT|true",
            "ms|SMALLINT|true",
            "ai|NUMERIC|true",
        ]
    );
}

#[tokio::test]
async fn a_materialized_view_stores_its_counts_and_sums_whole() {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    ok(
        &mut db.root,
        "CREATE MATERIALIZED VIEW mtotals AS SELECT count(*) AS c, sum(i) AS si, max(s) AS ms \
         FROM src",
    )
    .await;
    assert_eq!(
        lines(
            &mut db.root,
            "SELECT column_name, data_type FROM information_schema.columns \
             WHERE table_name = 'mtotals' ORDER BY ordinal_position"
        )
        .await,
        ["c|bigint", "si|bigint", "ms|smallint"]
    );
    ok(&mut db.root, "INSERT INTO src (i) VALUES (2000000000)").await;
    ok(&mut db.root, "REFRESH MATERIALIZED VIEW mtotals").await;
    assert_eq!(
        lines(&mut db.root, "SELECT c, si, ms FROM mtotals").await,
        ["3|6000000000|2"]
    );
}
